//! Process-scoped **virtual packages**: in-memory `BUILD` sources for packages that
//! have no build file on disk (opt-in manifest inference, `anneal --infer`).
//!
//! A caller installs a set of [`VirtualPackage`]s for one workspace root and keeps the
//! returned [`VirtualPackagesGuard`] alive for as long as loads should see them. Every
//! loader entry point (`load_package*`, `load_closure*`, `load_workspace*`) then
//! resolves a package as follows:
//!
//! 1. a regular `BUILD` / `BUILD.anneal` on disk **always wins** (explicit Starlark);
//! 2. otherwise an installed virtual package for that root supplies the source;
//! 3. otherwise the usual "no BUILD file" error.
//!
//! Virtual packages are never written to the checkout and never enter the persistent
//! load cache. When nothing is installed, the lookup is a single relaxed atomic load,
//! so default (non-inferring) behavior is unchanged.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use crate::build_file::{build_file_rel_path, BUILD_FILE_NAMES};
use crate::LoadError;

/// One in-memory package declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualPackage {
    package: String,
    build_file_name: &'static str,
    build_file: String,
    origin: String,
    source: String,
}

impl VirtualPackage {
    /// `package` is the `/`-separated package path (`""` for the root);
    /// `build_file_name` is the file this source stands in for (`BUILD` or
    /// `BUILD.anneal`), recorded in the graph so analysis attributes the package to
    /// the same path an explicit file would occupy; `origin` is a short human
    /// description (e.g. `inferred from web/package.json`).
    pub fn new(
        package: impl Into<String>,
        build_file_name: &str,
        origin: impl Into<String>,
        source: impl Into<String>,
    ) -> Result<Self, LoadError> {
        let package = package.into();
        let Some(&build_file_name) = BUILD_FILE_NAMES.iter().find(|&&n| n == build_file_name)
        else {
            return Err(LoadError::io(format!(
                "virtual package `{package}`: `{build_file_name}` is not a build file name"
            )));
        };
        if !valid_package_path(&package) {
            return Err(LoadError::io(format!(
                "virtual package `{package}`: not a valid workspace-relative package path"
            )));
        }
        let build_file = build_file_rel_path(&package, build_file_name);
        Ok(VirtualPackage {
            package,
            build_file_name,
            build_file,
            origin: origin.into(),
            source: source.into(),
        })
    }

    pub fn package(&self) -> &str {
        &self.package
    }

    /// Workspace-relative path the source stands in for (e.g. `web/BUILD`).
    pub fn build_file(&self) -> &str {
        &self.build_file
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    /// The filename used for diagnostics and target locations, marking that no such
    /// file exists on disk.
    pub(crate) fn diagnostic_filename(&self) -> String {
        format!("{} [inferred]", self.build_file)
    }
}

fn valid_package_path(package: &str) -> bool {
    anneal_core::Label::parse(&format!("//{package}:virtual")).is_ok_and(|l| l.package() == package)
}

/// The virtual packages installed for one workspace root.
#[derive(Debug, Default)]
pub struct VirtualPackages {
    packages: BTreeMap<String, Arc<VirtualPackage>>,
}

impl VirtualPackages {
    pub fn get(&self, package: &str) -> Option<&Arc<VirtualPackage>> {
        self.packages.get(package)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<VirtualPackage>> + '_ {
        self.packages.values()
    }

    pub fn len(&self) -> usize {
        self.packages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }
}

struct Installed {
    id: u64,
    /// Canonical root (lookup key) and the absolute root as given (fast prefix match).
    root: PathBuf,
    given_root: PathBuf,
    packages: Arc<VirtualPackages>,
}

static INSTALLED: RwLock<Vec<Installed>> = RwLock::new(Vec::new());
static INSTALLED_COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Uninstalls its virtual packages when dropped.
#[must_use = "virtual packages are uninstalled when the guard is dropped"]
#[derive(Debug)]
pub struct VirtualPackagesGuard {
    id: u64,
    packages: Arc<VirtualPackages>,
}

impl VirtualPackagesGuard {
    pub fn packages(&self) -> &VirtualPackages {
        &self.packages
    }
}

impl Drop for VirtualPackagesGuard {
    fn drop(&mut self) {
        let mut installed = INSTALLED.write().unwrap_or_else(|e| e.into_inner());
        installed.retain(|entry| entry.id != self.id);
        INSTALLED_COUNT.store(installed.len(), Ordering::Release);
    }
}

fn root_key(workspace_root: &Path) -> PathBuf {
    std::fs::canonicalize(workspace_root)
        .or_else(|_| std::path::absolute(workspace_root))
        .unwrap_or_else(|_| workspace_root.to_path_buf())
}

/// Install `packages` for `workspace_root` until the returned guard drops.
///
/// Duplicate package paths are rejected. Installing a second set for the same root
/// shadows the first until the second guard drops.
pub fn install_virtual_packages(
    workspace_root: &Path,
    packages: Vec<VirtualPackage>,
) -> Result<VirtualPackagesGuard, LoadError> {
    let mut map = BTreeMap::new();
    for pkg in packages {
        let name = pkg.package.clone();
        if map.insert(name.clone(), Arc::new(pkg)).is_some() {
            return Err(LoadError::io(format!(
                "virtual package `{name}` declared more than once"
            )));
        }
    }
    let packages = Arc::new(VirtualPackages { packages: map });
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut installed = INSTALLED.write().unwrap_or_else(|e| e.into_inner());
    installed.push(Installed {
        id,
        root: root_key(workspace_root),
        given_root: std::path::absolute(workspace_root)
            .unwrap_or_else(|_| workspace_root.to_path_buf()),
        packages: Arc::clone(&packages),
    });
    INSTALLED_COUNT.store(installed.len(), Ordering::Release);
    Ok(VirtualPackagesGuard { id, packages })
}

/// The virtual packages currently installed for `workspace_root`, if any.
pub fn installed_virtual_packages(workspace_root: &Path) -> Option<Arc<VirtualPackages>> {
    if INSTALLED_COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let key = root_key(workspace_root);
    let installed = INSTALLED.read().unwrap_or_else(|e| e.into_inner());
    installed
        .iter()
        .rev()
        .find(|entry| entry.root == key)
        .map(|entry| Arc::clone(&entry.packages))
}

/// The build file name a virtual package stands in for when `dir` (an absolute
/// directory, typically `workspace_root.join(package)`) is an installed virtual package.
pub(crate) fn virtual_build_file_at(dir: &Path) -> Option<&'static str> {
    if INSTALLED_COUNT.load(Ordering::Acquire) == 0 {
        return None;
    }
    let installed = INSTALLED.read().unwrap_or_else(|e| e.into_inner());
    let mut canonical: Option<Option<PathBuf>> = None;
    for entry in installed.iter().rev() {
        let rel = dir
            .strip_prefix(&entry.given_root)
            .ok()
            .map(Path::to_path_buf)
            .or_else(|| {
                let canon = canonical
                    .get_or_insert_with(|| std::fs::canonicalize(dir).ok())
                    .as_deref()?;
                canon.strip_prefix(&entry.root).ok().map(Path::to_path_buf)
            });
        let Some(rel) = rel else {
            continue;
        };
        let mut segments = Vec::new();
        for component in rel.components() {
            match component {
                std::path::Component::Normal(seg) => segments.push(seg.to_str()?),
                std::path::Component::CurDir => {}
                _ => return None,
            }
        }
        if let Some(vp) = entry.packages.get(&segments.join("/")) {
            return Some(vp.build_file_name);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        inspect_build_file, load_closure, load_package, load_workspace,
        load_workspace_cached_with_stats, BuildFileResolution,
    };
    use anneal_core::Label;
    use anneal_rules::builtin_rules;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn vp(package: &str, source: &str) -> VirtualPackage {
        VirtualPackage::new(package, "BUILD", "test", source).unwrap()
    }

    #[test]
    fn disk_wins_virtual_fills_gaps_and_guard_uninstalls() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "a/x.txt", "x");
        write(root, "b/y.txt", "y");
        write(
            root,
            "a/BUILD",
            "alias(name = \"disk\", actual = \"//b:virt\")\n",
        );
        let guard = install_virtual_packages(
            root,
            vec![
                vp("a", "filegroup(name = \"shadowed\", srcs = [])\n"),
                vp("b", "filegroup(name = \"virt\", srcs = [\"y.txt\"])\n"),
            ],
        )
        .unwrap();
        let registry = builtin_rules();

        let ws = load_workspace(root, &registry).unwrap();
        let labels: Vec<String> = ws.targets().map(|d| d.label.to_string()).collect();
        assert_eq!(labels, ["//a:disk", "//b:virt"]);
        assert_eq!(ws.virtual_origin("a"), None);
        assert_eq!(ws.virtual_origin("b"), Some("test"));
        assert_eq!(ws.build_file("b"), Some("b/BUILD"));
        let decl = ws.get(&Label::parse("//b:virt").unwrap()).unwrap();
        assert!(decl
            .location
            .as_deref()
            .unwrap()
            .starts_with("b/BUILD [inferred]"));

        // Explicit targets may depend on virtual ones through on-demand closures.
        let closure = load_closure(root, &Label::parse("//a:disk").unwrap(), &registry).unwrap();
        assert!(closure.get(&Label::parse("//b:virt").unwrap()).is_some());
        assert!(load_package(root, "b", &registry).is_ok());
        assert_eq!(
            inspect_build_file(&root.join("b")).unwrap(),
            BuildFileResolution::Found("BUILD")
        );

        drop(guard);
        assert!(load_package(root, "b", &registry).is_err());
        assert!(load_closure(root, &Label::parse("//a:disk").unwrap(), &registry).is_err());
        assert_eq!(
            inspect_build_file(&root.join("b")).unwrap(),
            BuildFileResolution::None
        );
        assert!(!root.join("b/BUILD").exists());
    }

    #[test]
    fn virtual_packages_bypass_the_persistent_cache_and_are_scoped_to_their_root() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "a/BUILD", "filegroup(name = \"disk\", srcs = [])\n");
        let cache_dir = root.join(".anneal/local/load-cache");
        let _guard = install_virtual_packages(
            root,
            vec![vp("b", "filegroup(name = \"virt\", srcs = [])\n")],
        )
        .unwrap();
        let registry = builtin_rules();
        for expected_misses in [1, 0] {
            let (graph, stats) =
                load_workspace_cached_with_stats(root, &registry, &cache_dir).unwrap();
            assert_eq!(graph.len(), 2);
            assert_eq!(stats.cache_misses, expected_misses);
            assert_eq!(stats.virtual_packages, 1);
        }
        // Another workspace never sees this root's virtual packages.
        assert!(load_workspace(other.path(), &registry).unwrap().is_empty());
        assert!(installed_virtual_packages(other.path()).is_none());
    }

    #[test]
    fn rejects_invalid_and_duplicate_packages() {
        assert!(VirtualPackage::new("../x", "BUILD", "o", "").is_err());
        assert!(VirtualPackage::new("a", "BUILD.txt", "o", "").is_err());
        let tmp = tempfile::tempdir().unwrap();
        assert!(install_virtual_packages(tmp.path(), vec![vp("a", ""), vp("a", "")]).is_err());
    }
}
