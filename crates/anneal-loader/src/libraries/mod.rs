//! External Starlark rule libraries: versioned, digest-pinned and offline.
//!
//! A workspace declares libraries in `anneal.libraries.toml`;
//! `anneal libraries sync` resolves them into `anneal.libraries.lock` and
//! materializes each locked tree under `.anneal/libraries/<tree digest>/`.
//! `BUILD` and `.bzl` files then `load("@alias//pkg:file.bzl", ...)`.
//!
//! Loading reads **only** the lock and the store. It never fetches, never
//! reads the manifest or a source, and verifies a library's complete tree
//! against the lock before evaluating any of its files. Missing or
//! tampered trees fail with a message naming `anneal libraries sync`.
//!
//! Edges are owned by the declaring side: the workspace sees only the
//! aliases it declared itself (never a library's transitive dependencies),
//! and a library sees only the aliases its own `anneal-library.toml`
//! declares. Inside a library, `//pkg:file.bzl` and `:file.bzl` resolve
//! within that library, so a library can never read workspace files.
//!
//! Package-cache invalidation is content based: evaluating a package that
//! used a library records the lock file and every loaded store file as
//! dependencies, so any lock change (upgrade, downgrade, revert) or store
//! edit re-evaluates exactly the affected packages.

pub mod lock;
pub mod resolve;
pub mod store;
pub mod tree;
pub mod version;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use lock::{
    index_path, validate_alias, validate_library_name, validate_source_name, validate_url,
    LockedLibrary, LockedOrigin, Lockfile, LOCK_FILE, MANIFEST_FILE,
};
pub use resolve::{resolve, Catalog, Requirement, Resolution};
pub use store::{StoreError, STORE_DIR};
pub use tree::{
    parse_sha256, render_sha256, LibraryTree, TreeDigest, LIBRARY_MANIFEST, MAX_FILES,
    MAX_FILE_BYTES, MAX_TREE_BYTES,
};
pub use version::{Version, VersionReq};

/// The library view used while evaluating one workspace: the parsed lock
/// plus per-session verification results.
pub(crate) struct External {
    workspace_root: PathBuf,
    lock: Lockfile,
    verified: RefCell<HashMap<String, Result<PathBuf, String>>>,
}

impl External {
    /// Open the workspace lock. `Ok(None)` when there is no lock.
    pub(crate) fn open(workspace_root: &Path) -> Result<Option<Self>, String> {
        Ok(Lockfile::read(workspace_root)?.map(|lock| External {
            workspace_root: workspace_root.to_path_buf(),
            lock,
            verified: RefCell::new(HashMap::new()),
        }))
    }

    /// Resolve `@alias` as seen from the workspace (`from = None`) or from a library.
    pub(crate) fn lookup(&self, from: Option<&str>, alias: &str) -> Result<&LockedLibrary, String> {
        let target = match from {
            None => self.lock.roots.get(alias).ok_or_else(|| {
                let transitive = self
                    .lock
                    .libraries
                    .values()
                    .any(|l| l.deps.contains_key(alias));
                let hint = if transitive {
                    " It is only a dependency of another library; edges are owned by the \
                     declaring side, so declare it in anneal.libraries.toml to use it directly."
                } else {
                    " Declare it in anneal.libraries.toml and run `anneal libraries sync`."
                };
                format!("`@{alias}` is not a library declared by this workspace.{hint}")
            })?,
            Some(lib) => {
                let locked = self
                    .lock
                    .libraries
                    .get(lib)
                    .ok_or_else(|| format!("library `{lib}` is not locked"))?;
                locked.deps.get(alias).ok_or_else(|| {
                    format!(
                        "library `{}@{}` loads `@{alias}`, which its anneal-library.toml does not declare",
                        locked.name, locked.version
                    )
                })?
            }
        };
        self.lock
            .libraries
            .get(target)
            .ok_or_else(|| format!("library `{target}` is not locked"))
    }

    /// Look up a locked library by name.
    pub(crate) fn library(&self, name: &str) -> Result<&LockedLibrary, String> {
        self.lock
            .libraries
            .get(name)
            .ok_or_else(|| format!("library `{name}` is not locked"))
    }

    /// The verified store directory of `lib` (verified once per session).
    pub(crate) fn dir(&self, lib: &LockedLibrary) -> Result<PathBuf, String> {
        if let Some(done) = self.verified.borrow().get(&lib.name) {
            return done.clone();
        }
        let result = store::verify(&self.workspace_root, &lib.tree).map_err(|e| {
            let rel = store::store_rel(&lib.tree);
            match e {
                StoreError::Missing => format!(
                    "library `{}@{}` is not materialized at {rel}; run `anneal libraries sync` \
                     (loads never fetch)",
                    lib.name, lib.version
                ),
                StoreError::Tampered(why) => format!(
                    "library `{}@{}` at {rel} does not match {LOCK_FILE} ({why}); \
                     run `anneal libraries sync` to restore it",
                    lib.name, lib.version
                ),
            }
        });
        self.verified
            .borrow_mut()
            .insert(lib.name.clone(), result.clone());
        result
    }
}
