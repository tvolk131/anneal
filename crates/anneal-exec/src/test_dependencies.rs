//! Optional registry dependency seed for selected incremental Cargo tests.
//! Only the pre-test, inventory-checked checkpoint can supply files. Never
//! give Cargo a workspace fingerprint, executable or build-script output
//! from a different revision, even when timestamps suggest it is fresh.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use crate::warm;

// Name alone is ambiguous if the lock includes a path package with that
// name. Also reject patches that give a registry package a local dependency:
// that dependency might have changed without changing the lockfile.
fn registry_names(lock: &toml::Table) -> Option<BTreeSet<&str>> {
    let packages = lock.get("package")?.as_array()?;
    let mut names = BTreeSet::new();
    let mut local = BTreeSet::new();
    let mut dependencies = BTreeSet::new();
    for package in packages {
        let name = package.get("name")?.as_str()?;
        let Some(source) = package.get("source") else {
            local.insert(name);
            continue;
        };
        if source.as_str()? != "registry+https://github.com/rust-lang/crates.io-index" {
            return None;
        }
        names.insert(name);
        if let Some(deps) = package.get("dependencies") {
            for dep in deps.as_array()? {
                dependencies.insert(dep.as_str()?.split_whitespace().next()?);
            }
        }
    }
    (!names.is_empty() && names.is_disjoint(&local) && dependencies.is_subset(&names))
        .then_some(names)
}

fn unit(name: &str) -> Option<(&str, &str)> {
    let (package, hash) = name.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((package, hash))
}

fn retain(dir: &Path, mut keep: impl FnMut(&str, bool) -> bool) -> io::Result<()> {
    // Directory iteration during deletion can skip entries on some volumes.
    // Finish enumeration before removing the first workspace fingerprint.
    let entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    for entry in entries {
        let is_dir = entry.file_type()?.is_dir();
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|name| keep(name, is_dir))
        {
            if is_dir {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

pub(super) fn restore(slot: &Path, cwd: &Path) -> io::Result<()> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let lock = fs::read_to_string(cwd.join("Cargo.lock"))?
        .parse::<toml::Table>()
        .map_err(|_| invalid())?;
    let names = registry_names(&lock).ok_or_else(invalid)?;
    let target = cwd.join("target");
    warm::clone_private(&slot.join("target"), &target)?;
    filter_target(&target, &names)
}

fn filter_target(target: &Path, names: &BTreeSet<&str>) -> io::Result<()> {
    // Cargo keys its own compiler probes by rustc fingerprint. Our checkpoint
    // also binds the toolchain, command, environment and sandbox path.
    retain(target, |name, dir| {
        matches!((name, dir), ("debug", true) | (".rustc_info.json", false))
    })?;
    let debug = target.join("debug");
    retain(&debug, |name, dir| {
        dir && matches!(name, ".fingerprint" | "build" | "deps")
    })?;
    let mut ids = BTreeSet::new();
    retain(&debug.join(".fingerprint"), |name, dir| {
        dir && unit(name)
            .is_some_and(|(package, id)| names.contains(package) && ids.insert(id.to_owned()))
    })?;
    if ids.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    retain(&debug.join("build"), |name, dir| {
        dir && unit(name).is_some_and(|(package, id)| names.contains(package) && ids.contains(id))
    })?;
    retain(&debug.join("deps"), |name, dir| {
        !dir && name.rsplit_once('.').is_some_and(|(stem, ext)| {
            matches!(ext, "d" | "rlib" | "rmeta" | "so" | "dylib")
                && unit(stem).is_some_and(|(_, id)| ids.contains(id))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unambiguous_self_contained_registry_graphs_qualify() {
        let registry = r#"
            [[package]]
            name = "registry-lib"
            source = "registry+https://github.com/rust-lang/crates.io-index"
        "#;
        let valid = |extra: &str| {
            registry_names(&format!("{registry}\n{extra}").parse().unwrap()).is_some()
        };
        assert!(valid(
            "[[package]]\nname='app'\ndependencies=['registry-lib']"
        ));
        assert!(!valid("[[package]]\nname='registry-lib'"));
        assert!(!valid(
            "dependencies=['patched 1.0.0']\n[[package]]\nname='patched'"
        ));
        assert!(!valid(
            "[[package]]\nname='git'\nsource='git+https://example.org'"
        ));
        assert!(!valid("dependencies=[42]"));
    }

    #[test]
    fn strips_workspace_code_build_outputs_and_unknown_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path();
        let keep = [
            "debug/.fingerprint/registry-lib-0123456789abcdef/lib-something",
            "debug/build/registry-lib-0123456789abcdef/out/generated.rs",
            "debug/deps/librenamed-0123456789abcdef.rlib",
            "debug/deps/renamed-0123456789abcdef.d",
        ];
        let drop = [
            "debug/.fingerprint/app-deadbeefdeadbeef/test-app",
            "debug/.fingerprint/registry-lib-invalid/test-app",
            "debug/build/app-deadbeefdeadbeef/out/workspace.rs",
            "debug/build/registry-lib-deadbeefdeadbeef/out/workspace.rs",
            "debug/deps/app-deadbeefdeadbeef",
            "debug/deps/libapp-deadbeefdeadbeef.rlib",
            "debug/deps/app-0123456789abcdef.o",
            "debug/app",
            "debug/incremental/state",
            "another/debug/deps/app",
        ];
        for path in keep.iter().chain(&drop) {
            let file = target.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"bytes").unwrap();
        }
        filter_target(target, &BTreeSet::from(["registry-lib"])).unwrap();
        for path in keep {
            assert!(target.join(path).is_file(), "{path}");
        }
        for path in drop {
            assert!(!target.join(path).exists(), "{path}");
        }
        assert!(filter_target(target, &BTreeSet::from(["other"])).is_err());
    }
}
