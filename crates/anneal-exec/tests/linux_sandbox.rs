#![cfg(target_os = "linux")]

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anneal_action::{Action, Toolchain};
use anneal_core::Digest;
use anneal_exec::{Executor, LocalExecutor};

fn bwrap_available() -> bool {
    Command::new("bwrap")
        .arg("--version")
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn output_text(exec: &LocalExecutor, result: &anneal_exec::ActionResult, name: &str) -> String {
    let digest = result.outputs.get(name).copied().unwrap();
    String::from_utf8(exec.cas().get(&digest).unwrap().unwrap()).unwrap()
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

fn declared_system_runtime() -> Option<(Toolchain, PathBuf)> {
    let shell = ["/usr/bin/sh", "/usr/bin/bash", "/usr/bin/dash"]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())?;
    let bin_dir = shell.parent()?.to_path_buf();
    let mut roots = vec![PathBuf::from("/usr")];
    for root in ["/lib", "/lib64"] {
        let path = PathBuf::from(root);
        if path.exists() {
            roots.push(path);
        }
    }
    let toolchain = Toolchain::new(
        "system-runtime",
        format!("shell={}", shell.display()),
        vec![bin_dir],
        roots,
    )
    .unwrap();
    Some((toolchain, shell))
}

fn declared_bash_runtime() -> Option<(Toolchain, PathBuf)> {
    let shell = ["/usr/bin/bash", "/bin/bash"]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())?;
    let bin_dir = shell.parent()?.to_path_buf();
    let mut roots = Vec::new();
    for root in ["/usr", "/bin", "/lib", "/lib64"] {
        let path = PathBuf::from(root);
        if path.exists() {
            roots.push(path);
        }
    }
    let toolchain = Toolchain::new(
        "bash-runtime",
        format!("bash={}", shell.display()),
        vec![bin_dir],
        roots,
    )
    .unwrap();
    Some((toolchain, shell))
}

fn path_env(runtime: &Toolchain) -> String {
    runtime.bin_dirs()[0].to_string_lossy().into_owned()
}

fn host_tempdir() -> Option<tempfile::TempDir> {
    let root = Path::new("/var/tmp");
    if !root.is_dir() {
        return None;
    }
    tempfile::Builder::new()
        .prefix("anneal-linux-sandbox-host-")
        .tempdir_in(root)
        .ok()
}

#[test]
fn sealed_action_cannot_read_host_paths_outside_the_sandbox_root() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let secret = dir.path().join("host-secret.txt");
    fs::write(&secret, b"secret").unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();

    let script = format!(
        "if cat {} >/dev/null 2>&1; then printf leaked; else printf denied; fi > out.txt",
        sh_quote(&secret)
    );
    let action = Action::builder("host-read", [shell_name.as_str(), "-c", &script])
        .toolchain(runtime)
        .env("PATH", path_env)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "denied");
}

#[test]
fn sealed_action_cannot_write_host_paths_outside_the_sandbox_root() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let Some(host_dir) = host_tempdir() else {
        eprintln!("skipping: /var/tmp is unavailable");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);
    let target = host_dir.path().join("pwned.txt");

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let script = format!(
        "if (printf pwned > {}) 2>/dev/null; then printf leaked; else printf denied; fi > out.txt",
        sh_quote(&target)
    );
    let action = Action::builder("host-write", [shell_name.as_str(), "-c", &script])
        .toolchain(runtime)
        .env("PATH", path_env)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "denied");
    assert!(!target.exists(), "sandbox wrote to an undeclared host path");
}

#[test]
fn sealed_action_cannot_escape_through_symlink_to_host_path() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let Some(host_dir) = host_tempdir() else {
        eprintln!("skipping: /var/tmp is unavailable");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);
    let secret = host_dir.path().join("secret.txt");
    fs::write(&secret, b"secret").unwrap();

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let script = format!(
        "ln -s {} escape-link\n\
         if cat escape-link >/dev/null 2>&1; then printf leaked; else printf denied; fi > out.txt",
        sh_quote(&secret)
    );
    let action = Action::builder("symlink-escape", [shell_name.as_str(), "-c", &script])
        .toolchain(runtime)
        .env("PATH", path_env)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "denied");
}

#[test]
fn sealed_action_gets_a_private_network_namespace_by_default() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "netns",
        [
            shell_name.as_str(),
            "-c",
            "if grep -Eq 'eth|en|wlan' /proc/net/dev; then printf leaked; else printf isolated; fi > out.txt",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("out", "out.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "isolated");
}

#[test]
fn sealed_action_cannot_connect_to_host_loopback_by_default() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, bash)) = declared_bash_runtime() else {
        eprintln!("skipping: no bash found");
        return;
    };
    let bash_name = bash.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let script = format!(
        "if (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null; then\n\
           printf connected > out.txt\n\
         else\n\
           printf isolated > out.txt\n\
         fi\n"
    );
    let action = Action::builder("loopback-connect", [bash_name.as_str(), "-c", &script])
        .toolchain(runtime)
        .env("PATH", path_env)
        .output("out", "out.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "isolated");
}

#[test]
fn fixed_output_action_with_network_capability_can_reach_host_loopback() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, bash)) = declared_bash_runtime() else {
        eprintln!("skipping: no bash found");
        return;
    };
    let bash_name = bash.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let script = format!(
        "if (exec 3<>/dev/tcp/127.0.0.1/{port}) 2>/dev/null; then\n\
           printf connected > out.txt\n\
         else\n\
           printf isolated > out.txt\n\
         fi\n"
    );
    let expected = Digest::of(b"connected");
    let action = Action::builder("fixed-output-loopback", [bash_name.as_str(), "-c", &script])
        .toolchain(runtime)
        .env("PATH", path_env)
        .output("out", "out.txt")
        .fixed_output(expected)
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "connected");
}

#[test]
fn sealed_action_only_sees_declared_roots_plus_sandbox_roots() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "visible-roots",
        [
            shell_name.as_str(),
            "-c",
            "for p in /bin/sh /etc/passwd /etc/group /etc/shadow /root /var /opt /nix/store; do\n\
               if test -e \"$p\"; then printf '%s\\n' \"$p\"; fi\n\
             done > visible.txt\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("visible", "visible.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(
        output_text(&exec, &result, "visible"),
        "/etc/passwd\n/etc/group\n"
    );
}

#[test]
fn sealed_action_gets_private_home_tmp_and_work_paths() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "private-dirs",
        [
            shell_name.as_str(),
            "-c",
            "printf '%s|%s|%s\\n' \"$HOME\" \"$TMPDIR\" \"$PWD\" > paths.txt\n\
             printf home > \"$HOME/home.txt\"\n\
             printf tmp > \"$TMPDIR/tmp.txt\"\n\
             if test -f /home/anneal/home.txt && test -f /tmp/tmp.txt; then\n\
               printf writable > writable.txt\n\
             else\n\
               printf missing > writable.txt\n\
             fi\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("paths", "paths.txt")
    .output("writable", "writable.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(
        output_text(&exec, &result, "paths"),
        "/home/anneal|/tmp|/work\n"
    );
    assert_eq!(output_text(&exec, &result, "writable"), "writable");
}

#[test]
fn sealed_action_has_fixed_hostname_and_no_effective_capabilities() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "identity-hardening",
        [
            shell_name.as_str(),
            "-c",
            "cat /proc/sys/kernel/hostname > hostname.txt\n\
             cap=missing\n\
             while read key value rest; do\n\
               if test \"$key\" = CapEff:; then cap=\"$value\"; fi\n\
             done < /proc/self/status\n\
             printf '%s' \"$cap\" > cap.txt\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("hostname", "hostname.txt")
    .output("cap", "cap.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "hostname"), "anneal\n");
    let cap = output_text(&exec, &result, "cap");
    assert_ne!(cap.trim(), "missing");
    assert!(
        cap.trim().chars().all(|c| c == '0'),
        "expected no effective capabilities, got {cap:?}"
    );
}

#[test]
fn sealed_action_has_normalized_uid_gid_and_groups() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "normalized-identity",
        [
            shell_name.as_str(),
            "-c",
            "printf 'env_user=%s\\n' \"$USER\" > identity.txt\n\
             printf 'uid=' >> identity.txt\n\
             id -u >> identity.txt\n\
             printf 'gid=' >> identity.txt\n\
             id -g >> identity.txt\n\
             printf 'groups=' >> identity.txt\n\
             id -G >> identity.txt\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("identity", "identity.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    let identity = output_text(&exec, &result, "identity");
    assert_eq!(
        identity,
        "env_user=anneal\nuid=1000\ngid=1000\ngroups=1000\n"
    );
}

#[test]
fn sealed_action_gets_synthetic_account_files() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "synthetic-account",
        [
            shell_name.as_str(),
            "-c",
            "cat /etc/passwd > account.txt\n\
             cat /etc/group >> account.txt\n\
             if (printf bad > /work/.anneal-synthetic-etc/passwd) 2>/dev/null; then\n\
               printf writable > backing.txt\n\
             else\n\
               printf readonly > backing.txt\n\
             fi\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("account", "account.txt")
    .output("backing", "backing.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(
        output_text(&exec, &result, "account"),
        "anneal:x:1000:1000:Anneal Sandbox:/home/anneal:/bin/sh\nanneal:x:1000:\n"
    );
    assert_eq!(output_text(&exec, &result, "backing"), "readonly");
}

#[test]
fn sealed_action_gets_private_writable_dev_shm() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let Some(host_shm) = Path::new("/dev/shm").is_dir().then(|| {
        tempfile::Builder::new()
            .prefix("anneal-linux-sandbox-shm-")
            .tempdir_in("/dev/shm")
    }) else {
        eprintln!("skipping: /dev/shm is unavailable");
        return;
    };
    let Ok(host_shm) = host_shm else {
        eprintln!("skipping: cannot create host /dev/shm tempdir");
        return;
    };
    let secret = host_shm.path().join("host-secret");
    fs::write(&secret, b"secret").unwrap();
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let script = format!(
        "if test -e {}; then printf leaked; else printf hidden; fi > visible.txt\n\
         if printf sandbox > /dev/shm/anneal-private-file && test -f /dev/shm/anneal-private-file; then\n\
           printf writable > writable.txt\n\
         else\n\
           printf broken > writable.txt\n\
         fi\n",
        sh_quote(&secret)
    );
    let action = Action::builder("private-dev-shm", [shell_name.as_str(), "-c", &script])
        .toolchain(runtime)
        .env("PATH", path_env)
        .output("visible", "visible.txt")
        .output("writable", "writable.txt")
        .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "visible"), "hidden");
    assert_eq!(output_text(&exec, &result, "writable"), "writable");
    assert!(!Path::new("/dev/shm/anneal-private-file").exists());
}

#[test]
fn sealed_action_gets_a_private_dev_pts_mount() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "private-dev-pts",
        [
            shell_name.as_str(),
            "-c",
            "if test -d /dev/pts; then printf visible; else printf missing; fi > pts.txt\n\
             if grep -q ' /dev/pts ' /proc/self/mountinfo; then\n\
               printf mounted > mount.txt\n\
             else\n\
               printf absent > mount.txt\n\
             fi\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("pts", "pts.txt")
    .output("mount", "mount.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "pts"), "visible");
    assert_eq!(output_text(&exec, &result, "mount"), "mounted");
}

#[test]
fn declared_inputs_are_read_only_and_do_not_corrupt_the_cas() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let action = Action::builder(
        "readonly-input",
        [
            shell_name.as_str(),
            "-c",
            "if (printf mutated > input.txt) 2>/dev/null; then\n\
               printf writable > write.txt\n\
             else\n\
               printf readonly > write.txt\n\
             fi\n\
             if rm input.txt 2>/dev/null; then\n\
               printf removed > unlink.txt\n\
             else\n\
               printf retained > unlink.txt\n\
             fi\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .source_input("input", "input.txt", digest)
    .output("write", "write.txt")
    .output("unlink", "unlink.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "write"), "readonly");
    assert_eq!(output_text(&exec, &result, "unlink"), "retained");
    assert_eq!(
        exec.cas().get(&digest).unwrap().as_deref(),
        Some(&b"original"[..])
    );
}

#[test]
fn large_input_subtrees_fit_bubblewrap_without_covering_writes() {
    let Some((runtime, shell)) = declared_system_runtime().filter(|_| bwrap_available()) else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let mut builder = Action::builder(
        "many-inputs",
        [
            shell.file_name().unwrap().to_str().unwrap(),
            "-ec",
            "test -f src/data/file3199
         if (echo edited > src/data/file0) 2>/dev/null; then exit 1; fi
         if rm src/data/file1 2>/dev/null; then exit 1; fi
         printf changed > src/private
         cat src/private src/data/file0 > src/result",
        ],
    )
    .env("PATH", path_env(&runtime))
    .toolchain(runtime)
    .writable_source_input("private", "src/private", digest)
    .output("out", "src/result");
    for index in 0..3200 {
        builder =
            builder.source_input(format!("f{index}"), format!("src/data/file{index}"), digest);
    }
    let result = exec.execute(&builder.build()).unwrap();
    assert!(result.success(), "{result:?}");
    assert_eq!(output_text(&exec, &result, "out"), "changedoriginal");
    assert_eq!(exec.cas().get(&digest).unwrap().unwrap(), b"original");
}

fn many_inputs_action(
    name: &str,
    script: &str,
    prefix: &str,
    count: usize,
    digest: Digest,
) -> Option<anneal_action::ActionBuilder> {
    let (runtime, shell) = declared_system_runtime().filter(|_| bwrap_available())?;
    let mut builder = Action::builder(
        name,
        [shell.file_name().unwrap().to_str().unwrap(), "-ec", script],
    )
    .env("PATH", path_env(&runtime))
    .toolchain(runtime);
    for index in 0..count {
        builder = builder.source_input(format!("f{index}"), format!("{prefix}file{index}"), digest);
    }
    Some(builder)
}

/// Past bwrap's argument cap, flat inputs in the working directory itself
/// become one immutable view. Declared writes stay fully writable, including
/// rename into an output; inputs stay read-only and the CAS intact.
#[test]
fn flat_inputs_past_the_cap_become_an_immutable_view_with_writable_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let Some(builder) = many_inputs_action(
        "flat-view",
        r#"test -f file3199
        read -r v < file0 || true; test "$v" = original
        if (echo edited > file0) 2>/dev/null; then exit 2; fi
        if rm file1 2>/dev/null; then exit 3; fi
        if mv file2 moved 2>/dev/null; then exit 4; fi
        # Documented limit: undeclared scratch directly in the view fails.
        if (: > scratch) 2>/dev/null; then exit 5; fi
        # Declared writes: scratch, rename and replace inside the output dir.
        printf changed > gen/private
        printf partial > out/result.tmp
        mv out/result.tmp out/result
        mkdir out/tree.tmp; printf x > out/tree.tmp/a; mv out/tree.tmp out/tree
        cat gen/private file0 >> out/result
        printf scratch > "$TMPDIR/s"; printf home > "$HOME/h""#,
        "",
        3200,
        digest,
    ) else {
        return;
    };
    let action = builder
        .writable_source_input("private", "gen/private", digest)
        .output("out", "out/result")
        .output_tree("tree", "out/tree")
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "{result:?}");
    assert_eq!(output_text(&exec, &result, "out"), "partialchangedoriginal");
    assert_eq!(exec.cas().get(&digest).unwrap().unwrap(), b"original");
}

/// A directory that directly holds a declared write must stay writable, so
/// past the cap its inputs cannot be sealed. Fail before launch, clearly.
#[test]
fn flat_inputs_next_to_a_declared_write_past_the_cap_fail_before_launch() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let Some(builder) =
        many_inputs_action("flat-write", "printf ok > src/result", "src/", 3200, digest)
    else {
        return;
    };
    let action = builder.output("out", "src/result").build();
    let message = match exec.execute(&action) {
        Ok(result) => {
            assert!(!result.success(), "{result:?}");
            format!("{result:?}")
        }
        Err(error) => error.to_string(),
    };
    assert!(
        message.contains("cannot seal 3200 read-only inputs under `src`"),
        "{message}"
    );
}

/// Below the cap every directory stays writable: tools may create undeclared
/// scratch next to their inputs, which stay read-only.
#[test]
fn below_the_cap_undeclared_scratch_next_to_inputs_still_works() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let Some(builder) = many_inputs_action(
        "scratch",
        r#"if (echo edited > src/data/file0) 2>/dev/null; then exit 2; fi
        mkdir src/data/__pycache__; printf x > src/data/__pycache__/m.pyc
        printf x > scratch
        printf ok > out/result"#,
        "src/data/",
        200,
        digest,
    ) else {
        return;
    };
    let result = exec
        .execute(&builder.output("out", "out/result").build())
        .unwrap();
    assert!(result.success(), "{result:?}");
}

/// The keyed opt-in groups input-only directories at any size. Scratch in
/// them then fails; the working directory itself is never grouped.
#[test]
fn keyed_opt_in_groups_input_only_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let Some(builder) = many_inputs_action(
        "grouped",
        r#"read -r v < src/data/file199 || true; test "$v" = original
        if (echo edited > src/data/file0) 2>/dev/null; then exit 2; fi
        if (: > src/data/scratch) 2>/dev/null; then exit 3; fi
        printf x > scratch
        printf ok > out/result"#,
        "src/data/",
        200,
        digest,
    ) else {
        return;
    };
    let action = builder
        .env("ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS", "1")
        .output("out", "out/result")
        .build();
    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "{result:?}");
    assert_eq!(exec.cas().get(&digest).unwrap().unwrap(), b"original");
}

#[test]
fn writable_inputs_are_private_copies_and_do_not_corrupt_the_cas() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    let action = Action::builder(
        "writable-input",
        [
            shell_name.as_str(),
            "-c",
            "printf mutated > input.txt\n\
             cat input.txt > out.txt\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .writable_source_input("input", "input.txt", digest)
    .output("out", "out.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "mutated");
    assert_eq!(
        exec.cas().get(&digest).unwrap().as_deref(),
        Some(&b"original"[..])
    );
}

#[test]
fn declared_toolchain_roots_are_visible_but_read_only() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };

    let dir = tempfile::tempdir().unwrap();
    let tool_root = dir.path().join("fake-toolchain");
    let bin = tool_root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let tool = bin.join("fake-tool");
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
            shell.display()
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
    let path_env = format!("{}:{}", bin.to_string_lossy(), path_env(&runtime));
    let action = Action::builder("tool", ["fake-tool"])
        .toolchain(toolchain)
        .toolchain(runtime)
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
fn declared_toolchain_actions_do_not_get_standard_host_mounts() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "no-standard-mounts",
        [
            shell_name.as_str(),
            "-c",
            "if test -e /bin/sh; then printf leaked; else printf hidden; fi > out.txt",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("out", "out.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    assert_eq!(output_text(&exec, &result, "out"), "hidden");
}

#[test]
fn documented_non_hermetic_kernel_and_device_surfaces_are_visible() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "documented-non-hermetic-surfaces",
        [
            shell_name.as_str(),
            "-c",
            "printf 'kernel=' > surfaces.txt\n\
             cat /proc/sys/kernel/osrelease >> surfaces.txt\n\
             printf 'cpus=' >> surfaces.txt\n\
             grep -c '^processor' /proc/cpuinfo >> surfaces.txt\n\
             if test -c /dev/null; then printf 'dev_null=visible\\n' >> surfaces.txt; fi\n\
             if test -c /dev/urandom; then printf 'dev_urandom=visible\\n' >> surfaces.txt; fi\n\
             printf 'time=' >> surfaces.txt\n\
             date +%s >> surfaces.txt\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("surfaces", "surfaces.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    let surfaces = output_text(&exec, &result, "surfaces");
    assert!(surfaces.contains("kernel="), "{surfaces}");
    assert!(surfaces.contains("cpus="), "{surfaces}");
    assert!(surfaces.contains("dev_null=visible"), "{surfaces}");
    assert!(surfaces.contains("dev_urandom=visible"), "{surfaces}");
    assert!(surfaces.contains("time="), "{surfaces}");
}

#[test]
fn documented_proc_mount_and_cgroup_surfaces_are_visible() {
    if !bwrap_available() {
        eprintln!("skipping: bwrap is not installed");
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        eprintln!("skipping: no /usr/bin shell found");
        return;
    };
    let shell_name = shell.file_name().unwrap().to_string_lossy().into_owned();
    let path_env = path_env(&runtime);

    let dir = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(dir.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "documented-proc-surfaces",
        [
            shell_name.as_str(),
            "-c",
            "if test -r /proc/self/mountinfo; then printf 'mountinfo=visible\\n'; fi > proc.txt\n\
             if test -r /proc/self/cgroup; then printf 'cgroup=visible\\n'; fi >> proc.txt\n\
             if grep -q ' /work ' /proc/self/mountinfo; then printf 'work_mount=visible\\n'; fi >> proc.txt\n\
             if grep -q ' /tmp ' /proc/self/mountinfo; then printf 'tmp_mount=visible\\n'; fi >> proc.txt\n",
        ],
    )
    .toolchain(runtime)
    .env("PATH", path_env)
    .output("proc", "proc.txt")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success());
    let proc = output_text(&exec, &result, "proc");
    assert!(proc.contains("mountinfo=visible"), "{proc}");
    assert!(proc.contains("cgroup=visible"), "{proc}");
    assert!(proc.contains("work_mount=visible"), "{proc}");
    assert!(proc.contains("tmp_mount=visible"), "{proc}");
}

#[test]
fn account_files_never_leave_read_only_directories_in_reusable_sandboxes() {
    if !bwrap_available() {
        return;
    }
    let Some((runtime, shell)) = declared_system_runtime() else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let action = Action::builder(
        "account-reuse",
        [
            shell.to_str().unwrap(),
            "-ec",
            "test ! -e /work/.anneal-synthetic-etc; cat /etc/passwd > out; mkdir -p cache",
        ],
    )
    .env("PATH", path_env(&runtime))
    .toolchain(runtime)
    .output("out", "out")
    .state_mutate(Digest::of(b"account-reuse"), vec![PathBuf::from("cache")])
    .build();
    // The old backing directory could not be rewritten by a non-root host
    // user. Check its absence too, so this catches regressions in root CI.
    for fresh in [true, false, true] {
        let result = exec.run_warm_uncached(&action, fresh).unwrap();
        assert!(result.success(), "{result:?}");
        assert!(output_text(&exec, &result, "out").starts_with("anneal:x:"));
    }
}

#[test]
fn private_loopback_isolates_from_host_while_providing_synthetic_hosts_and_sock_dir() {
    if !bwrap_available() {
        return;
    }
    let Some((runtime, bash)) = declared_bash_runtime() else {
        return;
    };
    let host_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = host_listener.local_addr().unwrap().port();

    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let script = format!(
        r#"
set -eu
grep -q '127.0.0.1 localhost' /etc/hosts
test -d "$ANNEAL_SERVICE_SOCK_DIR"
if exec 3<>/dev/tcp/127.0.0.1/{host_port} 2>/dev/null; then
  printf 'leaked\n' > out
else
  printf 'isolated\n' > out
fi
"#
    );
    let action = Action::builder(
        "private-loopback-isolation",
        [bash.to_str().unwrap(), "-c", &script],
    )
    .toolchain(runtime)
    .env("PATH", "/usr/bin:/bin")
    .local_ipc(anneal_action::LocalIpc::PrivateLoopback)
    .output("out", "out")
    .build();

    let result = exec.execute(&action).unwrap();
    assert!(result.success(), "{result:?}");
    assert_eq!(output_text(&exec, &result, "out"), "isolated\n");
    drop(host_listener);
}

/// Launch cost of sealed actions with many read-only file inputs, measured
/// through the real executor. Run explicitly, for example with
/// `scripts/virtualization-linux/bind-bench.sh`. Each record is one fresh
/// (uncached) action: staging + bwrap setup + guest + capture.
#[test]
#[ignore = "benchmark"]
fn bench_read_only_input_binds() {
    use std::io::Write;
    use std::time::Instant;

    let Some((runtime, shell)) = declared_system_runtime().filter(|_| bwrap_available()) else {
        return;
    };
    let sizes: Vec<usize> = std::env::var("ANNEAL_BIND_BENCH_SIZES")
        .unwrap_or_else(|_| "0 250 1000 2000 3200".into())
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    let reps: usize = std::env::var("ANNEAL_BIND_BENCH_REPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3);
    let label = std::env::var("ANNEAL_BIND_BENCH_LABEL").unwrap_or_else(|_| "current".into());
    let mut sink: Box<dyn Write> = match std::env::var_os("ANNEAL_BIND_BENCH_OUT") {
        Some(path) => Box::new(
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap(),
        ),
        None => Box::new(std::io::stderr()),
    };
    // nested: inputs under src/data, output elsewhere (groupable).
    // flat-root: inputs directly in the working directory, output nested.
    // flat-output: inputs and a file output directly in one directory.
    // nested-opt-in: nested, with the keyed grouping opt-in.
    let wanted = std::env::var("ANNEAL_BIND_BENCH_LAYOUTS")
        .unwrap_or_else(|_| "nested flat-root flat-output".into());
    let layouts: Vec<(&str, &str, &str)> = [
        ("nested", "src/data/", "out/result"),
        ("flat-root", "", "out/result"),
        ("flat-output", "src/", "src/result"),
        ("nested-opt-in", "src/data/", "out/result"),
    ]
    .into_iter()
    .filter(|(name, _, _)| wanted.split_whitespace().any(|w| w == *name))
    .collect();
    let tmp = tempfile::tempdir().unwrap();
    let exec = LocalExecutor::new(tmp.path().join(".anneal")).unwrap();
    let digest = exec.cas().put(b"original").unwrap();
    for &files in &sizes {
        for rep in 0..reps {
            for &(layout, prefix, output) in &layouts {
                let script = format!(
                    "if [ {files} -gt 0 ]; then read -r v < {prefix}file0 || true; test \"$v\" = original; \
                     if (echo x > {prefix}file0) 2>/dev/null; then exit 9; fi; fi; \
                     printf ok > {output}"
                );
                let mut builder = Action::builder(
                    format!("bench-{layout}-{files}"),
                    [shell.file_name().unwrap().to_str().unwrap(), "-ec", &script],
                )
                .env("PATH", path_env(&runtime))
                .env("BENCH_REP", format!("{label}-{rep}"))
                .toolchain(runtime.clone())
                .output("out", output);
                if layout == "nested-opt-in" {
                    builder = builder.env("ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS", "1");
                }
                for index in 0..files {
                    builder = builder.source_input(
                        format!("f{index}"),
                        format!("{prefix}file{index}"),
                        digest,
                    );
                }
                let action = builder.build();
                let start = Instant::now();
                let result = exec.execute(&action);
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                let ok = result.as_ref().is_ok_and(|r| r.success() && !r.cache_hit);
                writeln!(
                    sink,
                    "{{\"label\":\"{label}\",\"layout\":\"{layout}\",\"files\":{files},\"rep\":{rep},\"ms\":{ms:.1},\"ok\":{ok}}}"
                )
                .unwrap();
            }
        }
    }
    assert_eq!(exec.cas().get(&digest).unwrap().unwrap(), b"original");
}
