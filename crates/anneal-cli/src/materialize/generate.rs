//! `anneal gen`: one explicit verb for the checkout copies native editors and
//! tools read. It composes the existing writers and never relaxes them:
//! ignored groups follow setup (gitignored destinations, digest-guarded
//! writes, orphan pruning, edits refused) and tracked groups follow refresh
//! (whole declared set, clean committed copies only). Builds, tests and
//! verification never call this module, so ordinary commands do not write
//! generated files into the checkout.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anneal_core::Configuration;
use anneal_exec::materialize::MaterializeStore;

use crate::config::{open_workspace_store, ExecOptions};

pub(crate) fn generate(
    target: Option<&str>,
    check: bool,
    config: &Configuration,
    root: &Path,
    opts: &ExecOptions,
) -> Result<i32, String> {
    let mut entries = super::entries(root)?;
    if let Some(target) = target {
        entries.retain(|e| e.target == target);
        if entries.is_empty() {
            return Err(format!(
                "{target} has no [[materialize]] entry in anneal.toml; declare the consumer with target = \"{target}\" and ignore its destinations"
            ));
        }
    } else if entries.is_empty() {
        println!("No generated copies configured. Managed builds consume generated inputs directly. Add a [[materialize]] entry for each consumer a native tool reads.");
        return Ok(0);
    }
    // Groups are independent and every writer is guarded, so a stale or
    // refused group does not hide the state of the others.
    let mut status = 0;
    for entry in entries {
        println!("{}:", entry.target);
        let (mode, tracked) = if entry.native() {
            (super::Mode::Setup { check }, &[][..])
        } else if check {
            (super::Mode::Check, entry.tracked.as_slice())
        } else {
            (
                super::Mode::Write { force: false },
                entry.tracked.as_slice(),
            )
        };
        let code = super::apply_inner(&entry.target, mode, tracked, config, root, opts)?;
        status = status.max(code);
    }
    Ok(status)
}

/// Every checkout path `gen` may write: declared tracked copies plus the
/// materialization manifest. A watch ignores these so its own writes (and
/// edits that the guards would refuse anyway) never schedule another run.
pub(crate) fn owned_paths(root: &Path, opts: &ExecOptions) -> Result<BTreeSet<PathBuf>, String> {
    let mut owned: BTreeSet<PathBuf> = super::entries(root)?
        .into_iter()
        .flat_map(|e| e.tracked)
        .collect();
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let store = MaterializeStore::open(store.local_root().to_path_buf(), root)
        .map_err(|e| format!("reading materialize manifest: {e}"))?;
    owned.extend(store.paths());
    Ok(owned)
}
