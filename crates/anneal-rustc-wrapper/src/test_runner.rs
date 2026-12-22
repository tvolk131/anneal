//! Act as Cargo's native runner just long enough to capture its launch.
//! Both halves run inside the sandbox. The executor never reads guest argv
//! or environment data, and the record is outside the saved target tree.
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Launch {
    binary: PathBuf,
    cwd: PathBuf,
    env: Vec<(Vec<u8>, Vec<u8>)>,
}

// Cargo chooses the test executable, including its internal directory layout.
// Validate the sandbox boundary again on replay after checkpoint publication.
fn test_binary(root: &Path, binary: &Path) -> io::Result<bool> {
    if !binary.is_absolute() {
        return Ok(false);
    }
    let metadata = binary.symlink_metadata()?;
    Ok(metadata.is_file()
        && metadata.permissions().mode() & 0o111 != 0
        && binary
            .canonicalize()?
            .parent()
            .is_some_and(|dir| dir.starts_with(root.join("target"))))
}

fn launch(capture: bool) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let root = PathBuf::from(env::var_os("ANNEAL_RUSTC_SANDBOX_ROOT").ok_or_else(invalid)?)
        .canonicalize()?;
    let record = root.join(".tmp/.anneal-test-launch");
    let mut args = env::args_os().skip(2);
    let launch = if capture {
        let binary = PathBuf::from(args.next().ok_or_else(invalid)?);
        if args.next().is_some() {
            return Err(invalid());
        }
        Launch {
            binary,
            cwd: env::current_dir()?,
            env: env::vars_os()
                .map(|(k, v)| (k.into_vec(), v.into_vec()))
                .collect(),
        }
    } else {
        if !record.symlink_metadata()?.is_file() {
            return Err(invalid());
        }
        let file = fs::File::open(&record)?;
        fs::remove_file(&record)?;
        // serde_json reads one byte at a time. A Cargo environment can
        // otherwise cost tens of thousands of file reads per test launch.
        serde_json::from_reader(BufReader::new(file.take(16 * 1024 * 1024)))?
    };
    if !launch.cwd.is_absolute()
        || !launch.cwd.canonicalize()?.starts_with(&root)
        || !test_binary(&root, &launch.binary)?
    {
        return Err(invalid());
    }
    if capture {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(record)?;
        return file.write_all(&serde_json::to_vec(&launch)?);
    }
    let mut cmd = Command::new(&launch.binary);
    cmd.current_dir(launch.cwd).args(args).env_clear();
    for (k, v) in launch.env {
        cmd.env(OsString::from_vec(k), OsString::from_vec(v));
    }
    // A fresh compiler service is attached to the execution sandbox.
    for key in ["ANNEAL_RUSTC_CACHE_SOCK", "ANNEAL_RUSTC_SLOT_SOCK"] {
        cmd.env_remove(key);
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    Err(cmd.exec())
}

pub(super) fn run(capture: bool) -> ! {
    if let Err(error) = launch(capture) {
        eprintln!(
            "anneal: cannot {} Cargo test launch: {error}",
            if capture { "capture" } else { "replay" }
        );
        std::process::exit(101)
    }
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn runner_accepts_private_executables_independent_of_cargo_layout() {
        let root = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("anneal-runner-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let old = root.join("target/debug/deps/test");
        let new = root.join("target/debug/build/pkg/hash/out/test");
        for file in [&old, &new] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "test").unwrap();
            assert!(!test_binary(&root, file).unwrap());
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(test_binary(&root, file).unwrap());
        }
        assert!(!test_binary(&root, Path::new("relative")).unwrap());
        assert!(!test_binary(&root, &root.join("target")).unwrap());
        let external = root.join("outside");
        fs::create_dir(&external).unwrap();
        fs::rename(&new, external.join("test")).unwrap();
        symlink(&old, &new).unwrap();
        assert!(!test_binary(&root, &new).unwrap());
        symlink(&external, root.join("target/alias")).unwrap();
        assert!(!test_binary(&root, &root.join("target/alias/test")).unwrap());
        assert!(!test_binary(&root, &root.join("target/../outside/test")).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
