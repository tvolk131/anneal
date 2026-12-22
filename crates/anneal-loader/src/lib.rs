//! `anneal-loader` — turns `BUILD` files into a [`TargetGraph`] (§4).
//!
//! This crate **hides starlark-rust entirely**. Nothing in its public API mentions a
//! Starlark type: callers get a [`TargetGraph`] of [`TargetDecl`]s on success and a
//! structured [`LoadError`] (with a source location) on failure. The Starlark
//! evaluator, the rule-primitive globals, and value coercion are all internal.
//!
//! Loading one package is three steps:
//! 1. **Evaluate** the `BUILD` file. Rule primitives (`genrule`, `filegroup`,
//!    `alias`) are registered as globals; calling one records a raw target
//!    declaration plus its source location.
//! 2. **Validate** each raw declaration against the rule's [`AttrSchema`] (§4.3):
//!    required attributes present, no unknown attributes, values of the right type;
//!    string-typed label attributes are coerced into [`Label`]s.
//! 3. **Build** the [`TargetDecl`]s (label, kind, typed [`Attrs`], extracted
//!    dependency labels) and collect them into a [`TargetGraph`].
//!
//! [`AttrSchema`]: anneal_rules::AttrSchema
//! [`Attrs`]: anneal_rules::Attrs
//! [`Label`]: anneal_core::Label
//!
//! ## Milestone 1 scope
//!
//! Loads a single package's `BUILD` file. The restricted user-facing subset linting
//! (§4.2), `load()` of `*.bzl` libraries, and multi-package workspace walking are
//! additive and deferred. Rule primitives are the three first-party kinds.
//!
//! ## External rule libraries
//!
//! `load("@alias//pkg:file.bzl", ...)` resolves through `anneal.libraries.lock`
//! into the verified store; see [`libraries`]. Loads never fetch.

mod build_file;
mod cache;
mod error;
mod eval;
mod graph;
pub mod libraries;
mod validate;
mod virtual_packages;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use anneal_core::{Digest, Label};
use anneal_rules::RuleRegistry;

pub use build_file::{
    build_file_rel_path, inspect_build_file, is_build_file_name, resolve_package_build_file,
    BuildFileResolution, ALT_BUILD_FILE_NAME, BUILD_FILE_NAME, BUILD_FILE_NAMES,
};
pub use error::LoadError;
pub use graph::{TargetDecl, TargetGraph};
pub use virtual_packages::{
    install_virtual_packages, installed_virtual_packages, VirtualPackage, VirtualPackages,
    VirtualPackagesGuard,
};

/// Observability counters for one package, closure, or workspace load.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LoadStats {
    /// Packages served from the persistent content-verified load cache.
    pub cache_hits: usize,
    /// Packages evaluated live in Starlark.
    pub cache_misses: usize,
    /// Distinct `.bzl` modules evaluated live in Starlark during this load.
    pub bzl_evals: usize,
    /// Packages evaluated from in-memory virtual packages (never cached).
    pub virtual_packages: usize,
}

/// Load a package's `BUILD` file from a source string into a [`TargetGraph`].
///
/// `package` is the package path (e.g. `"crates/my_lib"`) used to form target
/// labels; `filename` is what appears in diagnostics.
pub fn load_package_str(
    package: &str,
    filename: &str,
    source: &str,
    registry: &RuleRegistry,
) -> Result<TargetGraph, LoadError> {
    let raw = eval::evaluate(None, filename, package, source)?;
    build_package_graph(package, filename, &raw, registry)
}

fn build_package_graph(
    package: &str,
    filename: &str,
    raw: &[eval::RawTarget],
    registry: &RuleRegistry,
) -> Result<TargetGraph, LoadError> {
    let mut graph = TargetGraph::default();
    graph.record_build_file(package.to_owned(), filename.to_owned());
    for raw_target in raw {
        graph.insert(validate::build_target(package, raw_target, registry)?);
    }
    Ok(graph)
}

/// Where a package's declarations come from.
enum PackageSource {
    /// A regular build file on disk (`BUILD` or `BUILD.anneal`).
    File(&'static str),
    /// An installed in-memory virtual package (no build file on disk).
    Virtual(Arc<VirtualPackage>),
}

/// Resolve a package: a regular build file on disk always wins; otherwise an
/// installed virtual package; otherwise the usual missing-file error.
fn resolve_package_source(
    workspace_root: &Path,
    package: &str,
    overlay: Option<&VirtualPackages>,
) -> Result<PackageSource, LoadError> {
    if let Some(overlay) = overlay {
        let dir = workspace_root.join(package);
        if matches!(
            build_file::inspect_build_file_on_disk(&dir),
            Ok(BuildFileResolution::None)
        ) {
            if let Some(vp) = overlay.get(package) {
                return Ok(PackageSource::Virtual(Arc::clone(vp)));
            }
        }
    }
    resolve_package_build_file(workspace_root, package).map(PackageSource::File)
}

fn load_virtual_package(
    vp: &VirtualPackage,
    registry: &RuleRegistry,
    session: &eval::EvalSession,
    stats: &mut LoadStats,
) -> Result<TargetGraph, LoadError> {
    let eval_out = session.evaluate(&vp.diagnostic_filename(), vp.package(), vp.source())?;
    let mut graph =
        build_package_graph(vp.package(), vp.build_file(), &eval_out.targets, registry)?;
    graph.record_virtual_origin(vp.package().to_owned(), vp.origin().to_owned());
    stats.virtual_packages += 1;
    Ok(graph)
}

#[allow(clippy::too_many_arguments)]
fn load_package_source(
    workspace_root: &Path,
    package: &str,
    source: &PackageSource,
    registry: &RuleRegistry,
    session: &eval::EvalSession,
    cache: &mut cache::PackageLoadCache,
    stats: &mut LoadStats,
) -> Result<TargetGraph, LoadError> {
    match source {
        PackageSource::File(file_name) => load_resolved_package(
            workspace_root,
            package,
            file_name,
            registry,
            session,
            cache,
            stats,
        ),
        PackageSource::Virtual(vp) => load_virtual_package(vp, registry, session, stats),
    }
}

fn load_resolved_package(
    workspace_root: &Path,
    package: &str,
    file_name: &'static str,
    registry: &RuleRegistry,
    session: &eval::EvalSession,
    cache: &mut cache::PackageLoadCache,
    stats: &mut LoadStats,
) -> Result<TargetGraph, LoadError> {
    let path = workspace_root.join(package).join(file_name);
    let bytes = std::fs::read(&path)
        .map_err(|e| LoadError::io(format!("reading {}: {e}", path.display())))?;
    let build_digest = Digest::of(&bytes);
    let filename = build_file_rel_path(package, file_name);

    if let Some(raw) = cache.lookup(package, file_name, build_digest) {
        if let Ok(graph) = build_package_graph(package, &filename, raw, registry) {
            stats.cache_hits += 1;
            return Ok(graph);
        }
    }

    let source = String::from_utf8(bytes)
        .map_err(|e| LoadError::io(format!("reading {}: {e}", path.display())))?;
    let eval_out = session.evaluate(&filename, package, &source)?;
    let graph = build_package_graph(package, &filename, &eval_out.targets, registry)?;
    cache.insert(
        package,
        file_name,
        build_digest,
        &eval_out.bzl_deps,
        &eval_out.targets,
    );
    stats.cache_misses += 1;
    Ok(graph)
}

/// Load a package's build file (`BUILD` or `BUILD.anneal`) from disk without writing
/// any cache files. Consults an existing persistent load cache read-only when present.
pub fn load_package(
    workspace_root: &Path,
    package: &str,
    registry: &RuleRegistry,
) -> Result<TargetGraph, LoadError> {
    let mut cache = cache::PackageLoadCache::open_read_only(workspace_root);
    let session = eval::EvalSession::new(Some(workspace_root));
    let mut stats = LoadStats::default();
    let overlay = installed_virtual_packages(workspace_root);
    let source = resolve_package_source(workspace_root, package, overlay.as_deref())?;
    load_package_source(
        workspace_root,
        package,
        &source,
        registry,
        &session,
        &mut cache,
        &mut stats,
    )
}

/// Load a package's build file from disk, reading and atomically updating the
/// content-verified persistent load cache under `cache_dir`.
pub fn load_package_cached(
    workspace_root: &Path,
    package: &str,
    registry: &RuleRegistry,
    cache_dir: &Path,
) -> Result<TargetGraph, LoadError> {
    let mut cache = cache::PackageLoadCache::open_read_write(workspace_root, cache_dir);
    let session = eval::EvalSession::new(Some(workspace_root));
    let mut stats = LoadStats::default();
    let overlay = installed_virtual_packages(workspace_root);
    let source = resolve_package_source(workspace_root, package, overlay.as_deref())?;
    let graph = load_package_source(
        workspace_root,
        package,
        &source,
        registry,
        &session,
        &mut cache,
        &mut stats,
    )?;
    cache.flush();
    Ok(graph)
}

/// Load the transitive **package closure** needed to analyze `target` without
/// writing any cache files.
///
/// Starts from `target`'s package, then loads any package introduced by a
/// cross-package dependency edge, repeating until the closure is covered, merging
/// every package's targets into one [`TargetGraph`]. Only **reachable** packages are
/// loaded — building one target in a large monorepo does not parse every `BUILD` file
/// (§4: cross-package on-demand loading is a loader concern; analysis stays a
/// single-graph consumer). The requested target's existence is the analyzer's check.
pub fn load_closure(
    workspace_root: &Path,
    target: &Label,
    registry: &RuleRegistry,
) -> Result<TargetGraph, LoadError> {
    load_closure_with_stats(workspace_root, target, registry).map(|(g, _)| g)
}

/// Like [`load_closure`], also returning load cache hit/miss and `.bzl` evaluation counts.
pub fn load_closure_with_stats(
    workspace_root: &Path,
    target: &Label,
    registry: &RuleRegistry,
) -> Result<(TargetGraph, LoadStats), LoadError> {
    let mut cache = cache::PackageLoadCache::open_read_only(workspace_root);
    load_closure_inner(workspace_root, target, registry, &mut cache)
}

/// Load the transitive package closure, reading and atomically updating the
/// content-verified persistent load cache under `cache_dir`.
pub fn load_closure_cached(
    workspace_root: &Path,
    target: &Label,
    registry: &RuleRegistry,
    cache_dir: &Path,
) -> Result<TargetGraph, LoadError> {
    load_closure_cached_with_stats(workspace_root, target, registry, cache_dir).map(|(g, _)| g)
}

/// Like [`load_closure_cached`], also returning load cache hit/miss and `.bzl` evaluation counts.
pub fn load_closure_cached_with_stats(
    workspace_root: &Path,
    target: &Label,
    registry: &RuleRegistry,
    cache_dir: &Path,
) -> Result<(TargetGraph, LoadStats), LoadError> {
    let mut cache = cache::PackageLoadCache::open_read_write(workspace_root, cache_dir);
    let result = load_closure_inner(workspace_root, target, registry, &mut cache)?;
    cache.flush();
    Ok(result)
}

fn load_closure_inner(
    workspace_root: &Path,
    target: &Label,
    registry: &RuleRegistry,
    cache: &mut cache::PackageLoadCache,
) -> Result<(TargetGraph, LoadStats), LoadError> {
    let session = eval::EvalSession::new(Some(workspace_root));
    let mut stats = LoadStats::default();
    let mut combined = TargetGraph::default();
    let mut loaded: BTreeSet<String> = BTreeSet::new();
    let mut pending: Vec<String> = vec![target.package().to_owned()];
    let overlay = installed_virtual_packages(workspace_root);

    while let Some(package) = pending.pop() {
        if !loaded.insert(package.clone()) {
            continue; // already merged (a package reached by more than one edge)
        }
        let source = resolve_package_source(workspace_root, &package, overlay.as_deref())?;
        let package_graph = load_package_source(
            workspace_root,
            &package,
            &source,
            registry,
            &session,
            cache,
            &mut stats,
        )?;
        for decl in package_graph.targets() {
            for dep in &decl.deps {
                if !loaded.contains(dep.package()) {
                    pending.push(dep.package().to_owned());
                }
            }
        }
        combined.merge(package_graph);
    }
    stats.bzl_evals = session.bzl_evals();
    Ok((combined, stats))
}

/// Load **every** package in the workspace into one [`TargetGraph`] by walking the tree
/// for `BUILD` / `BUILD.anneal` files, without writing any cache files.
///
/// Unlike [`load_closure`] (on-demand from a single target), this enumerates the *whole*
/// workspace — required for reverse-dependency queries like `affected`, which must know
/// every target that *could* depend on a changed one (§11.3). Directories like `.git`,
/// the `.anneal` store, `target/`, and `node_modules` are skipped.
pub fn load_workspace(
    workspace_root: &Path,
    registry: &RuleRegistry,
) -> Result<TargetGraph, LoadError> {
    load_workspace_with_stats(workspace_root, registry).map(|(g, _)| g)
}

/// Like [`load_workspace`], also returning load cache hit/miss and `.bzl` evaluation counts.
pub fn load_workspace_with_stats(
    workspace_root: &Path,
    registry: &RuleRegistry,
) -> Result<(TargetGraph, LoadStats), LoadError> {
    let mut cache = cache::PackageLoadCache::open_read_only(workspace_root);
    load_workspace_inner(workspace_root, registry, &mut cache)
}

/// Load every package in the workspace, reading and atomically updating the
/// content-verified persistent load cache under `cache_dir`.
pub fn load_workspace_cached(
    workspace_root: &Path,
    registry: &RuleRegistry,
    cache_dir: &Path,
) -> Result<TargetGraph, LoadError> {
    load_workspace_cached_with_stats(workspace_root, registry, cache_dir).map(|(g, _)| g)
}

/// Like [`load_workspace_cached`], also returning load cache hit/miss and `.bzl` evaluation counts.
pub fn load_workspace_cached_with_stats(
    workspace_root: &Path,
    registry: &RuleRegistry,
    cache_dir: &Path,
) -> Result<(TargetGraph, LoadStats), LoadError> {
    let mut cache = cache::PackageLoadCache::open_read_write(workspace_root, cache_dir);
    let result = load_workspace_inner(workspace_root, registry, &mut cache)?;
    cache.flush();
    Ok(result)
}

fn load_workspace_inner(
    workspace_root: &Path,
    registry: &RuleRegistry,
    cache: &mut cache::PackageLoadCache,
) -> Result<(TargetGraph, LoadStats), LoadError> {
    let mut packages = Vec::new();
    collect_packages(workspace_root, Path::new(""), &mut packages)?;
    let overlay = installed_virtual_packages(workspace_root);

    let session = eval::EvalSession::new(Some(workspace_root));
    let mut stats = LoadStats::default();
    let mut combined = TargetGraph::default();
    let mut live_packages = BTreeSet::new();
    for (package, file_name) in packages {
        let package_graph = load_resolved_package(
            workspace_root,
            &package,
            file_name,
            registry,
            &session,
            cache,
            &mut stats,
        )?;
        live_packages.insert(package);
        combined.merge(package_graph);
    }
    // Explicit packages on disk win; virtual packages fill only the remaining gaps.
    // They are never cached, so they never enter `live_packages`.
    if let Some(overlay) = overlay.as_deref() {
        for vp in overlay.iter() {
            if live_packages.contains(vp.package()) {
                continue;
            }
            let source = resolve_package_source(workspace_root, vp.package(), Some(overlay))?;
            let package_graph = load_package_source(
                workspace_root,
                vp.package(),
                &source,
                registry,
                &session,
                cache,
                &mut stats,
            )?;
            combined.merge(package_graph);
        }
    }
    cache.retain_packages(&live_packages);
    stats.bzl_evals = session.bzl_evals();
    Ok((combined, stats))
}

/// Directories never descended into while scanning for `BUILD` / `BUILD.anneal` files.
const WORKSPACE_IGNORED_DIRS: &[&str] =
    &[".git", ".hg", ".svn", ".anneal", "target", "node_modules"];

/// Recursively collect `(package, build_file_name)` pairs (directories containing a
/// regular `BUILD` or `BUILD.anneal` file), relative to the workspace root and
/// `/`-separated. Symlinked directories, CMake build output directories
/// (`CMakeCache.txt`), and nested standalone workspaces (subdirectories containing
/// their own `anneal.toml`) are skipped. Dual regular declarations (`BUILD` +
/// `BUILD.anneal`) return an error.
fn collect_packages(
    root: &Path,
    rel: &Path,
    out: &mut Vec<(String, &'static str)>,
) -> Result<(), LoadError> {
    let dir = root.join(rel);
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| LoadError::io(format!("scanning {}: {e}", dir.display())))?;
    let mut has_build = false;
    let mut has_alt = false;
    let mut subdirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| LoadError::io(format!("scanning {}: {e}", dir.display())))?;
        let file_type = entry
            .file_type()
            .map_err(|e| LoadError::io(format!("scanning {}: {e}", dir.display())))?;
        let name = entry.file_name();
        if !rel.as_os_str().is_empty()
            && ((name == OsStr::new("anneal.toml")
                && (file_type.is_file() || entry.path().is_file()))
                || (name == OsStr::new("CMakeCache.txt") && file_type.is_file()))
        {
            return Ok(());
        }
        if file_type.is_file() {
            if name == OsStr::new(BUILD_FILE_NAME) {
                has_build = true;
            } else if name == OsStr::new(ALT_BUILD_FILE_NAME) {
                has_alt = true;
            }
        } else if file_type.is_dir() {
            // `file_type` does not follow symlinks, so a symlinked dir reports as a symlink
            // (not a dir) and is skipped — avoiding symlink cycles.
            if WORKSPACE_IGNORED_DIRS
                .iter()
                .any(|ig| OsStr::new(ig) == name)
            {
                continue;
            }
            subdirs.push(name);
        }
    }
    let pkg = package_path(rel);
    match (has_build, has_alt) {
        (true, true) => return Err(build_file::ambiguous_build_file_error(&pkg)),
        (true, false) => out.push((pkg, BUILD_FILE_NAME)),
        (false, true) => out.push((pkg, ALT_BUILD_FILE_NAME)),
        (false, false) => {}
    }
    subdirs.sort();
    for name in subdirs {
        collect_packages(root, &rel.join(name), out)?;
    }
    Ok(())
}

/// A relative path as a `/`-separated package path (empty string for the root package).
fn package_path(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}
