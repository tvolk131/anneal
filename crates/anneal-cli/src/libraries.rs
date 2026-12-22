//! `anneal libraries`: versioned, digest-pinned external Starlark rule libraries.
//!
//! * `sync` resolves `anneal.libraries.toml` into `anneal.libraries.lock`
//!   (keeping locked versions that still satisfy it) and materializes every
//!   locked tree under `.anneal/libraries/`. `--locked` refuses to change the
//!   lock (CI).
//! * `check` verifies manifest, lock and store offline without writing.
//! * `update [LIB...]` moves libraries to the newest allowed versions.
//! * `list`, `pack` and `gc` inspect the graph, publish deterministic
//!   archives and prune unreferenced store entries.
//!
//! Only `sync` and `update` read sources or the network. Loads read the lock
//! and the store only (see `anneal_loader::libraries`). No library or
//! project code runs on the host at any point: libraries are Starlark that
//! the sandboxed evaluator runs during loading.

mod archive;
mod manifest;
mod source;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anneal_core::Digest;
use anneal_loader::libraries::{
    render_sha256, resolve, store, LibraryTree, LockedLibrary, LockedOrigin, Lockfile, Requirement,
    StoreError, Version, LIBRARY_MANIFEST, LOCK_FILE, MANIFEST_FILE, STORE_DIR,
};
use serde::Serialize;

use manifest::{LibraryManifest, SpecOrigin, WorkspaceManifest};
use source::{parse_manifest, Sources};

#[derive(clap::Args, Clone, Debug)]
pub struct Args {
    #[command(subcommand)]
    pub command: Sub,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum Sub {
    /// Resolve anneal.libraries.toml into anneal.libraries.lock and materialize locked libraries.
    Sync {
        /// Fail instead of changing anneal.libraries.lock (for CI).
        #[arg(long)]
        locked: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify manifest, lock and materialized libraries offline, without writing.
    Check {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Move libraries (all, or the named ones) to the newest versions the manifest allows.
    Update {
        /// Library names to update; omit to update every library.
        libraries: Vec<String>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the locked library graph and store status.
    List {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write a deterministic library archive for an index directory or a URL.
    Pack {
        /// Library directory containing anneal-library.toml.
        dir: PathBuf,
        /// Archive path to write.
        #[arg(long, conflicts_with = "index", required_unless_present = "index")]
        out: Option<PathBuf>,
        /// Publish into an index directory as NAME/VERSION.tar.gz (never overwrites a release).
        #[arg(long)]
        index: Option<PathBuf>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove store entries the lock no longer references.
    Gc {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(root: &Path, args: &Args) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    match &args.command {
        Sub::Sync { locked, json } => sync(root, Mode::Sync { locked: *locked }, *json),
        Sub::Update { libraries, json } => sync(root, Mode::Update(libraries.clone()), *json),
        Sub::Check { json } => check(root, *json),
        Sub::List { json } => list(root, *json),
        Sub::Pack {
            dir,
            out,
            index,
            json,
        } => pack(dir, out.as_deref(), index.as_deref(), *json),
        Sub::Gc { json } => gc(root, *json),
    }
}

enum Mode {
    Sync { locked: bool },
    Update(Vec<String>),
}

#[derive(Debug, Serialize, Clone)]
struct Problem {
    code: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    library: Option<String>,
    message: String,
}

impl Problem {
    fn new(code: &'static str, library: Option<&str>, message: String) -> Self {
        Problem {
            code,
            library: library.map(str::to_owned),
            message,
        }
    }
}

#[derive(Serialize)]
struct LibraryRow {
    name: String,
    version: String,
    tree: String,
    origin: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    archive: Option<String>,
    deps: BTreeMap<String, String>,
    store: &'static str,
}

#[derive(Serialize)]
struct Change {
    library: String,
    from: Option<String>,
    to: Option<String>,
}

fn require_manifest(root: &Path) -> Result<WorkspaceManifest, String> {
    WorkspaceManifest::read(root)?.ok_or_else(|| {
        format!(
            "no {MANIFEST_FILE} in {}; create one, for example:\n\n{}",
            root.display(),
            manifest::EXAMPLE
        )
    })
}

fn read_lock(root: &Path) -> Result<Option<Lockfile>, String> {
    Lockfile::read(root).map_err(|e| {
        format!("{e}\nThe lock is generated; fix it or delete it and run `anneal libraries sync`.")
    })
}

fn origin_text(origin: &LockedOrigin) -> String {
    match origin {
        LockedOrigin::Index { source, path } => format!("{source}:{path}"),
        LockedOrigin::Url { url } => url.clone(),
    }
}

fn store_status(root: &Path, lib: &LockedLibrary) -> &'static str {
    match store::verify(root, &lib.tree) {
        Ok(_) => "ok",
        Err(StoreError::Missing) => "missing",
        Err(StoreError::Tampered(_)) => "tampered",
    }
}

fn rows(root: &Path, lock: &Lockfile) -> Vec<LibraryRow> {
    lock.libraries
        .values()
        .map(|l| LibraryRow {
            name: l.name.clone(),
            version: l.version.to_string(),
            tree: l.tree.to_string(),
            origin: origin_text(&l.origin),
            archive: l.archive.as_ref().map(render_sha256),
            deps: l.deps.clone(),
            store: store_status(root, l),
        })
        .collect()
}

/// Every way `lock` fails to implement `manifest`, given the manifests of
/// the locked libraries that could be read.
fn lock_problems(
    manifest: &WorkspaceManifest,
    lock: &Lockfile,
    manifests: &BTreeMap<String, LibraryManifest>,
) -> Vec<Problem> {
    let mut out = Vec::new();
    let mut stale = |lib: Option<&str>, msg: String| out.push(Problem::new("lock_stale", lib, msg));
    for (alias, spec) in &manifest.libraries {
        let Some(name) = lock.roots.get(alias) else {
            stale(
                None,
                format!("`@{alias}` is declared in {MANIFEST_FILE} but not locked"),
            );
            continue;
        };
        if name != &spec.library {
            stale(
                Some(name),
                format!(
                    "`@{alias}` is locked to `{name}` but declared as `{}`",
                    spec.library
                ),
            );
            continue;
        }
        let Some(locked) = lock.libraries.get(name) else {
            continue;
        };
        if !spec.req.matches(&locked.version) {
            stale(
                Some(name),
                format!(
                    "locked `{name}` {} does not satisfy `@{alias}` = {}",
                    locked.version, spec.req
                ),
            );
        }
        let origin_ok = match (&spec.origin, &locked.origin) {
            (SpecOrigin::Url { url, sha256 }, LockedOrigin::Url { url: u }) => {
                url == u && locked.archive == Some(*sha256)
            }
            (SpecOrigin::Index(Some(want)), LockedOrigin::Index { source, .. }) => want == source,
            (SpecOrigin::Index(None), LockedOrigin::Index { source, .. }) => {
                manifest.sources.contains_key(source)
            }
            _ => false,
        };
        if !origin_ok {
            stale(
                Some(name),
                format!("`@{alias}` source, URL or sha256 changed since `{name}` was locked"),
            );
        }
    }
    for alias in lock.roots.keys() {
        if !manifest.libraries.contains_key(alias) {
            stale(None, format!("`@{alias}` is locked but no longer declared"));
        }
    }
    let reachable = lock.reachable();
    for (name, locked) in &lock.libraries {
        if !reachable.contains(name) {
            stale(
                Some(name),
                format!("`{name}` is locked but nothing depends on it"),
            );
        }
        if let LockedOrigin::Index { source, .. } = &locked.origin {
            if !manifest.sources.contains_key(source) {
                stale(
                    Some(name),
                    format!(
                        "`{name}` was locked from source {source:?}, which is no longer declared"
                    ),
                );
            }
        }
        let Some(m) = manifests.get(name) else {
            continue;
        };
        let declared: BTreeSet<&String> = m.deps.keys().collect();
        let recorded: BTreeSet<&String> = locked.deps.keys().collect();
        if declared != recorded {
            stale(
                Some(name),
                format!(
                    "`{name}` {} declares different dependencies than the lock records",
                    locked.version
                ),
            );
            continue;
        }
        for (alias, Requirement { library, req }) in &m.deps {
            match lock.libraries.get(library) {
                Some(dep)
                    if locked.deps.get(alias) == Some(library) && req.matches(&dep.version) => {}
                Some(dep) => stale(
                    Some(name),
                    format!(
                        "`{name}` {} requires `{library}` {req} as `@{alias}`, but {} {} is locked",
                        locked.version, dep.name, dep.version
                    ),
                ),
                None => stale(
                    Some(name),
                    format!(
                        "`{name}` {} requires `{library}`, which is not locked",
                        locked.version
                    ),
                ),
            }
        }
    }
    out
}

fn sync(root: &Path, mode: Mode, json: bool) -> Result<i32, String> {
    let manifest = require_manifest(root)?;
    let old = read_lock(root)?;
    let (locked_only, update) = match &mode {
        Mode::Sync { locked } => (*locked, None),
        Mode::Update(names) => (false, Some(names.clone())),
    };
    if locked_only && old.is_none() {
        return Err(format!(
            "--locked requires an existing {LOCK_FILE}; run `anneal libraries sync`"
        ));
    }
    if let Some(names) = &update {
        for name in names {
            let known = manifest.libraries.values().any(|s| &s.library == name)
                || old.as_ref().is_some_and(|l| l.libraries.contains_key(name));
            if !known {
                return Err(format!("`{name}` is not a declared or locked library"));
            }
        }
    }

    // Fast path: the existing lock still implements the manifest. Only
    // missing trees are read from their pinned origins.
    let mut plan: Option<(Lockfile, Vec<LibraryTree>, source::Stats)> = None;
    if let (Some(lock), None) = (&old, &update) {
        let mut sources = Sources::new(root, &manifest, Some(lock), BTreeSet::new());
        let mut manifests = BTreeMap::new();
        let mut trees = Vec::new();
        let mut failure = None;
        for locked in lock.libraries.values() {
            match sources.fetch_locked(locked) {
                Ok(f) => {
                    manifests.insert(locked.name.clone(), f.manifest.clone());
                    if !f.from_store {
                        trees.push(f.tree.clone());
                    }
                }
                Err(e) => {
                    failure = Some(e);
                    break;
                }
            }
        }
        let problems = match &failure {
            Some(_) => Vec::new(),
            None => lock_problems(&manifest, lock, &manifests),
        };
        if failure.is_none() && problems.is_empty() {
            plan = Some((lock.clone(), trees, sources.stats));
        } else if locked_only {
            if let Some(e) = failure {
                return Err(e);
            }
            let list: Vec<String> = problems
                .iter()
                .map(|p| format!("  - {}", p.message))
                .collect();
            return Err(format!(
                "{LOCK_FILE} is out of date with {MANIFEST_FILE}:\n{}\nrun `anneal libraries sync` without --locked to update it",
                list.join("\n")
            ));
        }
    }

    let (new_lock, trees, stats) = match plan {
        Some(plan) => plan,
        None => {
            let accept: BTreeSet<String> = match &update {
                Some(names) if names.is_empty() => old
                    .as_ref()
                    .map(|l| l.libraries.keys().cloned().collect())
                    .unwrap_or_default(),
                Some(names) => names.iter().cloned().collect(),
                None => BTreeSet::new(),
            };
            let prefer: BTreeMap<String, Version> = old
                .as_ref()
                .map(|l| {
                    l.libraries
                        .values()
                        .filter(|l| !accept.contains(&l.name))
                        .map(|l| (l.name.clone(), l.version.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let mut sources = Sources::new(root, &manifest, old.as_ref(), accept);
            let roots: BTreeMap<String, Requirement> = manifest
                .libraries
                .iter()
                .map(|(alias, spec)| {
                    (
                        alias.clone(),
                        Requirement {
                            library: spec.library.clone(),
                            req: spec.req.clone(),
                        },
                    )
                })
                .collect();
            let resolution = resolve(&roots, &mut sources, &prefer)?;
            let mut lock = Lockfile {
                roots: resolution.roots.clone(),
                libraries: BTreeMap::new(),
            };
            let mut trees = Vec::new();
            for (name, (version, deps)) in &resolution.libraries {
                let f = sources.fetch(name, version)?;
                if !f.from_store {
                    trees.push(f.tree.clone());
                }
                lock.libraries.insert(
                    name.clone(),
                    LockedLibrary {
                        name: name.clone(),
                        version: version.clone(),
                        origin: f.origin.clone(),
                        archive: f.archive,
                        tree: f.tree.digest(),
                        deps: deps.clone(),
                    },
                );
            }
            lock.validate()?;
            if locked_only && old.as_ref() != Some(&lock) {
                return Err(format!(
                    "{LOCK_FILE} would change; run `anneal libraries sync` without --locked"
                ));
            }
            (lock, trees, sources.stats)
        }
    };

    let mut materialized = Vec::new();
    for tree in &trees {
        let digest = tree.digest();
        if store::materialize(root, tree)? {
            if let Some(l) = new_lock.libraries.values().find(|l| l.tree == digest) {
                materialized.push(format!("{}@{}", l.name, l.version));
            }
        }
    }
    // Anything still missing (e.g. a store entry deleted mid-run) is an error.
    for l in new_lock.libraries.values() {
        if let Err(e) = store::verify(root, &l.tree) {
            return Err(format!(
                "{}@{} is not materialized: {e:?}",
                l.name, l.version
            ));
        }
    }

    let text = new_lock.render();
    let lock_path = root.join(LOCK_FILE);
    let current = fs::read_to_string(&lock_path).ok();
    let written = current.as_deref() != Some(text.as_str());
    if written {
        write_atomic(root, &lock_path, text.as_bytes())?;
    }
    let changes = diff(old.as_ref(), &new_lock);
    let command = if update.is_some() { "update" } else { "sync" };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "version": 1,
                "ok": true,
                "command": command,
                "lock": if written { "written" } else { "unchanged" },
                "changes": changes,
                "materialized": materialized,
                "store_reads": stats.store_reads,
                "source_reads": stats.source_reads,
                "network_fetches": stats.network_fetches,
                "libraries": rows(root, &new_lock),
            })
        );
    } else {
        for c in &changes {
            match (&c.from, &c.to) {
                (None, Some(to)) => println!("  + {} {to}", c.library),
                (Some(from), None) => println!("  - {} {from}", c.library),
                (Some(from), Some(to)) if from == to => {
                    println!("  ~ {} {to} (content accepted)", c.library)
                }
                (Some(from), Some(to)) => println!("  {} {from} -> {to}", c.library),
                (None, None) => {}
            }
        }
        for m in &materialized {
            println!("materialized {m}");
        }
        println!(
            "{} {} librar{} ({} {})",
            if command == "update" {
                "updated"
            } else {
                "synced"
            },
            new_lock.libraries.len(),
            if new_lock.libraries.len() == 1 {
                "y"
            } else {
                "ies"
            },
            LOCK_FILE,
            if written { "written" } else { "unchanged" }
        );
    }
    Ok(0)
}

fn diff(old: Option<&Lockfile>, new: &Lockfile) -> Vec<Change> {
    let empty = Lockfile::default();
    let old = old.unwrap_or(&empty);
    let names: BTreeSet<&String> = old.libraries.keys().chain(new.libraries.keys()).collect();
    names
        .into_iter()
        .filter_map(|name| {
            let a = old.libraries.get(name);
            let b = new.libraries.get(name);
            let same = match (a, b) {
                (Some(a), Some(b)) => a.version == b.version && a.tree == b.tree,
                _ => false,
            };
            (!same).then(|| Change {
                library: name.clone(),
                from: a.map(|l| l.version.to_string()),
                to: b.map(|l| l.version.to_string()),
            })
        })
        .collect()
}

fn write_atomic(root: &Path, path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(format!(
                "{} is not a regular file; refusing to replace it",
                path.display()
            ));
        }
    }
    let tmp = root.join(format!(".{LOCK_FILE}.tmp-{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file =
        fs::File::create_new(&tmp).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    let result = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("writing {}: {e}", path.display()));
    }
    Ok(())
}

fn check(root: &Path, json: bool) -> Result<i32, String> {
    let mut problems = Vec::new();
    let manifest = match WorkspaceManifest::read(root) {
        Ok(m) => m,
        Err(e) => {
            problems.push(Problem::new("manifest_invalid", None, e));
            None
        }
    };
    let lock = match Lockfile::read(root) {
        Ok(l) => l,
        Err(e) => {
            problems.push(Problem::new("lock_invalid", None, e));
            None
        }
    };
    let mut manifests = BTreeMap::new();
    if let Some(lock) = &lock {
        for l in lock.libraries.values() {
            match store::read(root, &l.tree) {
                Ok(tree) => match parse_manifest(&tree, &l.name, &l.version) {
                    Ok(m) => {
                        manifests.insert(l.name.clone(), m);
                    }
                    Err(e) => problems.push(Problem::new("tampered", Some(&l.name), e)),
                },
                Err(StoreError::Missing) => problems.push(Problem::new(
                    "not_materialized",
                    Some(&l.name),
                    format!(
                        "`{}` {} is not materialized at {}; run `anneal libraries sync`",
                        l.name,
                        l.version,
                        store::store_rel(&l.tree)
                    ),
                )),
                Err(StoreError::Tampered(why)) => problems.push(Problem::new(
                    "tampered",
                    Some(&l.name),
                    format!(
                        "`{}` {} at {} does not match {LOCK_FILE} ({why}); run `anneal libraries sync`",
                        l.name,
                        l.version,
                        store::store_rel(&l.tree)
                    ),
                )),
            }
        }
    }
    match (&manifest, &lock) {
        (Some(m), Some(l)) => problems.extend(lock_problems(m, l, &manifests)),
        (Some(m), None) if problems.is_empty() && !m.libraries.is_empty() => problems.push(Problem::new(
            "lock_missing",
            None,
            format!("{MANIFEST_FILE} declares libraries but there is no {LOCK_FILE}; run `anneal libraries sync`"),
        )),
        (None, Some(_)) if problems.is_empty() => problems.push(Problem::new(
            "manifest_missing",
            None,
            format!("{LOCK_FILE} exists without {MANIFEST_FILE}"),
        )),
        _ => {}
    }
    let ok = problems.is_empty();
    if json {
        println!(
            "{}",
            serde_json::json!({
                "version": 1,
                "ok": ok,
                "command": "check",
                "problems": problems,
                "libraries": lock.as_ref().map(|l| rows(root, l)).unwrap_or_default(),
            })
        );
    } else if ok {
        let n = lock.as_ref().map_or(0, |l| l.libraries.len());
        println!("libraries ok: {n} locked and verified");
    } else {
        for p in &problems {
            println!("{}: {}", p.code, p.message);
        }
    }
    Ok(if ok { 0 } else { 1 })
}

fn list(root: &Path, json: bool) -> Result<i32, String> {
    let lock =
        read_lock(root)?.ok_or_else(|| format!("no {LOCK_FILE}; run `anneal libraries sync`"))?;
    if json {
        println!(
            "{}",
            serde_json::json!({
                "version": 1,
                "ok": true,
                "command": "list",
                "roots": lock.roots,
                "libraries": rows(root, &lock),
            })
        );
        return Ok(0);
    }
    fn walk(
        root: &Path,
        lock: &Lockfile,
        alias: &str,
        name: &str,
        depth: usize,
        seen: &mut Vec<String>,
    ) {
        let Some(l) = lock.libraries.get(name) else {
            return;
        };
        let status = store_status(root, l);
        println!(
            "{}@{alias} -> {} {} [{}] {}",
            "  ".repeat(depth),
            l.name,
            l.version,
            status,
            origin_text(&l.origin)
        );
        if seen.contains(&l.name) {
            return;
        }
        seen.push(l.name.clone());
        for (a, dep) in &l.deps {
            walk(root, lock, a, dep, depth + 1, seen);
        }
        seen.pop();
    }
    for (alias, name) in &lock.roots {
        walk(root, &lock, alias, name, 0, &mut Vec::new());
    }
    Ok(0)
}

fn pack(dir: &Path, out: Option<&Path>, index: Option<&Path>, json: bool) -> Result<i32, String> {
    let tree = LibraryTree::from_source_dir(dir)?;
    let manifest = LibraryManifest::parse(
        tree.manifest()
            .ok_or_else(|| format!("{} has no {LIBRARY_MANIFEST}", dir.display()))?,
    )
    .map_err(|e| format!("{LIBRARY_MANIFEST}: {e}"))?;
    let bytes = archive::pack(&tree)?;
    // Round-trip through the reader every consumer uses.
    if archive::read_tar_gz(&bytes)?.digest() != tree.digest() {
        return Err("packed archive does not round-trip; refusing to publish it".into());
    }
    let sha = Digest::of(&bytes);
    let (dest, immutable) = match (out, index) {
        (Some(out), _) => (out.to_path_buf(), false),
        (None, Some(index)) => (
            index
                .join(&manifest.name)
                .join(format!("{}.tar.gz", manifest.version)),
            true,
        ),
        (None, None) => return Err("pass --out FILE or --index DIR".into()),
    };
    let status = match fs::read(&dest) {
        Ok(existing) if existing == bytes => "unchanged",
        Ok(_) if immutable => {
            return Err(format!(
                "{} already exists with different content; published versions are immutable, \
                 bump the version in {LIBRARY_MANIFEST}",
                dest.display()
            ))
        }
        _ => {
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("creating {}: {e}", parent.display()))?;
            }
            let tmp = dest.with_extension(format!("tmp-{}", std::process::id()));
            fs::write(&tmp, &bytes)
                .and_then(|()| fs::rename(&tmp, &dest))
                .map_err(|e| {
                    let _ = fs::remove_file(&tmp);
                    format!("writing {}: {e}", dest.display())
                })?;
            "written"
        }
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "version": 1,
                "ok": true,
                "command": "pack",
                "name": manifest.name,
                "library_version": manifest.version.to_string(),
                "path": dest,
                "status": status,
                "files": tree.files().len(),
                "bytes": bytes.len(),
                "tree": tree.digest().to_string(),
                "sha256": render_sha256(&sha),
            })
        );
    } else {
        println!(
            "{} {} {} {} ({} files, {} bytes)",
            status,
            manifest.name,
            manifest.version,
            dest.display(),
            tree.files().len(),
            bytes.len()
        );
        println!("tree   {}", tree.digest());
        println!("sha256 {}", render_sha256(&sha));
        println!(
            "pin it with: {} = {{ url = \"https://…/{}-{}.tar.gz\", sha256 = \"{}\" }}",
            manifest.name,
            manifest.name,
            manifest.version,
            render_sha256(&sha)
        );
    }
    Ok(0)
}

fn gc(root: &Path, json: bool) -> Result<i32, String> {
    let lock = read_lock(root)?;
    let keep = lock
        .as_ref()
        .map(|l| l.libraries.values().map(|l| l.tree).collect())
        .unwrap_or_default();
    let removed = store::gc(root, &keep)?;
    if json {
        println!(
            "{}",
            serde_json::json!({"version": 1, "ok": true, "command": "gc", "removed": removed})
        );
    } else {
        println!(
            "removed {} unreferenced entr{} from {STORE_DIR}",
            removed.len(),
            if removed.len() == 1 { "y" } else { "ies" }
        );
    }
    Ok(0)
}
