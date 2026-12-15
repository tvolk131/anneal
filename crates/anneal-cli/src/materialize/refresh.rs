//! Native setup is explicit. Checked-in copies must remain visible to source
//! walks and must never enter the manifest that authorizes clean or pruning.
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anneal_core::{Configuration, Digest, Label};
use anneal_exec::materialize::MaterializeStore;
use anneal_exec::LocalExecutor;
use serde::Deserialize;

use crate::config::ExecOptions;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    pub target: String,
    #[serde(default)]
    pub(super) tracked: Vec<PathBuf>,
}

pub(crate) fn entries(root: &Path) -> Result<Vec<Entry>, String> {
    let Some(value) = crate::settings::read(&root.join("anneal.toml"))?.remove("materialize")
    else {
        return Ok(Vec::new());
    };
    let entries: Vec<Entry> = value
        .try_into()
        .map_err(|e| format!("anneal.toml [[materialize]]: {e}"))?;
    let mut labels = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for entry in &entries {
        let label =
            Label::parse(&entry.target).map_err(|e| format!("invalid materialize target: {e}"))?;
        if label.subtarget().is_some() || label.to_string() != entry.target || !labels.insert(label)
        {
            return Err(format!(
                "expected a unique canonical materialize target: {}",
                entry.target
            ));
        }
        for path in &entry.tracked {
            super::validate_destination(path)?;
            if !paths.insert(path) {
                return Err(format!("duplicate tracked destination: {}", path.display()));
            }
        }
    }
    Ok(entries)
}

impl Entry {
    pub(crate) fn native(&self) -> bool {
        self.tracked.is_empty()
    }
}

pub fn configured(
    target: Option<&str>,
    check: bool,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let mut entries = entries(root)?;
    entries.retain(|e| target.is_none_or(|t| t == e.target));
    if entries.is_empty() {
        return Err("no matching [[materialize]] entry in anneal.toml; declare a consumer with target = \"//pkg:name\"".into());
    }
    let mut status = 0;
    for entry in entries {
        println!("{}:", entry.target);
        let code = super::apply_inner(
            &entry.target,
            if check {
                super::Mode::Check
            } else {
                super::Mode::Write { force: false }
            },
            &entry.tracked,
            config,
            root,
            opts,
        )?;
        status = status.max(code);
        if code != 0 && !check {
            break;
        }
    }
    Ok(status)
}

pub(super) fn tracked(
    root: &Path,
    exec: &LocalExecutor,
    store: &MaterializeStore,
    expected: &[PathBuf],
    files: &[(PathBuf, Digest)],
    check: bool,
) -> Result<i32, String> {
    let desired: BTreeSet<_> = files.iter().map(|(p, _)| p).collect();
    let declared: BTreeSet<_> = expected.iter().collect();
    if desired != declared || desired.len() != files.len() {
        return Err(format!(
            "tracked destinations must match the entire generated set; declared {declared:?}, generated {desired:?}"
        ));
    }

    // Preflight the entire group before replacing even one file. Prepare
    // same-directory temporaries so an individual publish is an atomic rename.
    let owned = store.paths();
    let mut writes = Vec::new();
    let mut stale = false;
    for (path, digest) in files {
        if owned.contains(path) {
            return Err(format!(
                "{} already belongs to the untracked materialization manifest",
                path.display()
            ));
        }
        let dest = root.join(path);
        let exists = super::destination_exists(root, path, "refresh")?;
        let read = || fs::read(&dest).map_err(|e| format!("reading {}: {e}", path.display()));
        let old = if exists { Some(read()?) } else { None };
        if old
            .as_ref()
            .is_some_and(|bytes| Digest::of(bytes) == *digest)
        {
            println!("   fresh  {}", path.display());
            continue;
        }
        if check {
            println!("   STALE  {}", path.display());
            stale = true;
            continue;
        }
        let bytes = old.ok_or_else(|| {
            format!(
                "refusing to recreate missing tracked file {}",
                path.display()
            )
        })?;
        anneal_query::changes::check_committed_file(root, path, &bytes)
            .map_err(|e| e.to_string())?;
        let blob = exec
            .cas()
            .get(digest)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing generated blob {digest}"))?;
        let prepare = || -> std::io::Result<_> {
            let mut file = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
            file.write_all(&blob)?;
            let mode = fs::metadata(&dest)?.permissions().mode() & 0o777;
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(mode))?;
            Ok(file)
        };
        let temp = prepare().map_err(|e| format!("preparing {}: {e}", path.display()))?;
        writes.push((path, Digest::of(&bytes), temp));
    }
    for (path, previous, temp) in writes {
        let dest = root.join(path);
        super::destination_exists(root, path, "refresh")?;
        let bytes = fs::read(&dest).map_err(|e| format!("checking {}: {e}", path.display()))?;
        if Digest::of(&bytes) != previous {
            return Err(format!("{} changed during refresh", path.display()));
        }
        temp.persist(&dest)
            .map_err(|e| format!("writing {}: {e}", path.display()))?;
        println!("   updated  {}", path.display());
    }
    Ok(i32::from(stale))
}
