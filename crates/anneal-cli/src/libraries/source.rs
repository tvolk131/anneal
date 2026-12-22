//! Obtaining library trees for resolution and materialization.
//!
//! Only `anneal libraries sync|update` construct a [`Sources`]; loads never
//! do. A tree is taken from the verified store when the lock already pins
//! that exact library and origin (no source or network access), otherwise
//! from its origin: an index directory, an index archive, or a pinned URL.
//! A locked version whose origin now serves different bytes is refused
//! unless the caller explicitly accepts it (`update NAME`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use anneal_core::Digest;
use anneal_loader::libraries::{
    index_path, render_sha256, store, Catalog, LibraryTree, LockedLibrary, LockedOrigin, Lockfile,
    Requirement, Version, LIBRARY_MANIFEST,
};

use super::archive::{read_tar_gz, MAX_ARCHIVE_BYTES};
use super::manifest::{LibraryManifest, SpecOrigin, WorkspaceManifest};

/// A library tree with everything the lock records about it.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub tree: LibraryTree,
    pub manifest: LibraryManifest,
    pub origin: LockedOrigin,
    pub archive: Option<Digest>,
    /// Read from the store rather than the origin.
    pub from_store: bool,
}

/// Counters for reporting.
#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub store_reads: usize,
    pub source_reads: usize,
    pub network_fetches: usize,
}

pub struct Sources<'a> {
    root: &'a Path,
    manifest: &'a WorkspaceManifest,
    lock: Option<&'a Lockfile>,
    /// Libraries whose locked content may change (explicit `update`).
    accept_changes: BTreeSet<String>,
    listings: BTreeMap<String, BTreeMap<Version, LockedOrigin>>,
    fetched: BTreeMap<(String, Version), Fetched>,
    pub stats: Stats,
}

impl<'a> Sources<'a> {
    pub fn new(
        root: &'a Path,
        manifest: &'a WorkspaceManifest,
        lock: Option<&'a Lockfile>,
        accept_changes: BTreeSet<String>,
    ) -> Self {
        Sources {
            root,
            manifest,
            lock,
            accept_changes,
            listings: BTreeMap::new(),
            fetched: BTreeMap::new(),
            stats: Stats::default(),
        }
    }

    fn url_spec(&self, library: &str) -> Option<(&str, Digest)> {
        self.manifest
            .libraries
            .values()
            .find_map(|spec| match &spec.origin {
                SpecOrigin::Url { url, sha256 } if spec.library == library => {
                    Some((url.as_str(), *sha256))
                }
                _ => None,
            })
    }

    fn source_for(&self, library: &str) -> Result<String, String> {
        let explicit = self
            .manifest
            .libraries
            .values()
            .find_map(|spec| match &spec.origin {
                SpecOrigin::Index(Some(source)) if spec.library == library => Some(source.clone()),
                _ => None,
            });
        if let Some(source) = explicit {
            return Ok(source);
        }
        let found: Vec<&String> = self
            .manifest
            .sources
            .iter()
            .filter(|(_, s)| fs::symlink_metadata(s.path.join(library)).is_ok_and(|m| m.is_dir()))
            .map(|(name, _)| name)
            .collect();
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            [] => {
                let searched: Vec<String> = self
                    .manifest
                    .sources
                    .iter()
                    .map(|(n, s)| format!("{n} ({})", s.display))
                    .collect();
                Err(format!(
                    "library `{library}` was not found in any source{}",
                    if searched.is_empty() {
                        "; declare [sources] in anneal.libraries.toml".to_owned()
                    } else {
                        format!(" (searched {})", searched.join(", "))
                    }
                ))
            }
            many => Err(format!(
                "library `{library}` is offered by several sources ({}); pick one with \
                 `source = \"...\"` on its [libraries] entry",
                many.iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    fn listing(&mut self, library: &str) -> Result<&BTreeMap<Version, LockedOrigin>, String> {
        if !self.listings.contains_key(library) {
            let url = self.url_spec(library).map(|(u, _)| u.to_owned());
            let listing = if let Some(url) = url {
                // A URL pins one archive; its manifest names the version.
                let fetched = self.fetch_url(library, url)?;
                let version = fetched.manifest.version.clone();
                let origin = fetched.origin.clone();
                self.fetched
                    .insert((library.to_owned(), version.clone()), fetched);
                BTreeMap::from([(version, origin)])
            } else {
                let source = self.source_for(library)?;
                self.list_index(&source, library)?
            };
            self.listings.insert(library.to_owned(), listing);
        }
        Ok(&self.listings[library])
    }

    fn list_index(
        &self,
        source: &str,
        library: &str,
    ) -> Result<BTreeMap<Version, LockedOrigin>, String> {
        let src = self
            .manifest
            .sources
            .get(source)
            .ok_or_else(|| format!("unknown source {source:?}"))?;
        let dir = src.path.join(library);
        let entries = fs::read_dir(&dir).map_err(|e| {
            format!(
                "listing library `{library}` in source {source} ({}): {e}",
                src.display
            )
        })?;
        let mut out = BTreeMap::new();
        for entry in entries {
            let entry = entry.map_err(|e| format!("listing {}: {e}", dir.display()))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let (version_text, archive) = match name.strip_suffix(".tar.gz") {
                Some(v) => (v, true),
                None => (name.as_str(), false),
            };
            let Ok(version) = Version::parse(version_text) else {
                continue; // README, notes, ...
            };
            let origin = LockedOrigin::Index {
                source: source.to_owned(),
                path: index_path(library, &version, archive),
            };
            if out.insert(version.clone(), origin).is_some() {
                return Err(format!(
                    "source {source} offers `{library}` {version} both as a directory and an archive"
                ));
            }
        }
        Ok(out)
    }

    /// The tree for `library@version` from the listed origin.
    pub fn fetch(&mut self, library: &str, version: &Version) -> Result<&Fetched, String> {
        let key = (library.to_owned(), version.clone());
        if !self.fetched.contains_key(&key) {
            let origin = self
                .listing(library)?
                .get(version)
                .cloned()
                .ok_or_else(|| format!("library `{library}` has no version {version}"))?;
            let fetched = self.fetch_origin(library, version, &origin, None)?;
            self.fetched.insert(key.clone(), fetched);
        }
        Ok(&self.fetched[&key])
    }

    /// The tree for a locked entry, verified against its tree digest: from
    /// the store when intact, else from its recorded origin.
    pub fn fetch_locked(&mut self, locked: &LockedLibrary) -> Result<&Fetched, String> {
        let key = (locked.name.clone(), locked.version.clone());
        if !self.fetched.contains_key(&key) {
            let fetched = self.fetch_origin(
                &locked.name,
                &locked.version,
                &locked.origin,
                locked.archive,
            )?;
            if fetched.tree.digest() != locked.tree {
                return Err(changed(locked, &fetched));
            }
            self.fetched.insert(key.clone(), fetched);
        }
        Ok(&self.fetched[&key])
    }

    fn locked_entry(
        &self,
        library: &str,
        version: &Version,
        origin: &LockedOrigin,
    ) -> Option<&'a LockedLibrary> {
        self.lock?
            .libraries
            .get(library)
            .filter(|l| &l.version == version && &l.origin == origin)
    }

    fn fetch_origin(
        &mut self,
        library: &str,
        version: &Version,
        origin: &LockedOrigin,
        expected_archive: Option<Digest>,
    ) -> Result<Fetched, String> {
        let locked = self.locked_entry(library, version, origin);
        // The store copy is authoritative for an exactly locked library,
        // unless `update` was asked to re-read its origin.
        if let Some(locked) = locked.filter(|_| !self.accept_changes.contains(library)) {
            if let Ok(tree) = store::read(self.root, &locked.tree) {
                self.stats.store_reads += 1;
                let manifest = parse_manifest(&tree, library, version)?;
                return Ok(Fetched {
                    tree,
                    manifest,
                    origin: origin.clone(),
                    archive: locked.archive,
                    from_store: true,
                });
            }
        }
        let (tree, archive) = match origin {
            LockedOrigin::Index { source, path } => {
                let src = self.manifest.sources.get(source).ok_or_else(|| {
                    format!(
                        "`{library}` {version} is locked from source {source:?}, which \
                             anneal.libraries.toml no longer declares"
                    )
                })?;
                let abs = src.path.join(path);
                self.stats.source_reads += 1;
                if path.ends_with(".tar.gz") {
                    let bytes = read_limited(&abs)?;
                    let digest = Digest::of(&bytes);
                    let tree = read_tar_gz(&bytes)
                        .map_err(|e| format!("{library} {version} ({}): {e}", abs.display()))?;
                    (tree, Some(digest))
                } else {
                    let tree = LibraryTree::from_source_dir(&abs)
                        .map_err(|e| format!("{library} {version} ({}): {e}", abs.display()))?;
                    (tree, None)
                }
            }
            LockedOrigin::Url { url } => {
                let fetched = self.fetch_url(library, url.clone())?;
                (fetched.tree, fetched.archive)
            }
        };
        if let (Some(expected), Some(actual)) = (expected_archive, archive) {
            if expected != actual && !self.accept_changes.contains(library) {
                return Err(format!(
                    "archive for `{library}` {version} has digest {} but {} expects {}; \
                     refusing changed release content",
                    render_sha256(&actual),
                    anneal_loader::libraries::LOCK_FILE,
                    render_sha256(&expected)
                ));
            }
        }
        let manifest = parse_manifest(&tree, library, version)?;
        let fetched = Fetched {
            tree,
            manifest,
            origin: origin.clone(),
            archive,
            from_store: false,
        };
        if let Some(locked) = locked {
            if fetched.tree.digest() != locked.tree && !self.accept_changes.contains(library) {
                return Err(changed(locked, &fetched));
            }
        }
        Ok(fetched)
    }

    fn fetch_url(&mut self, library: &str, url: String) -> Result<Fetched, String> {
        let expected = self
            .url_spec(library)
            .filter(|(u, _)| *u == url)
            .map(|(_, sha)| sha)
            .or_else(|| {
                self.lock
                    .and_then(|l| l.libraries.get(library))
                    .filter(|l| matches!(&l.origin, LockedOrigin::Url { url: u } if *u == url))
                    .and_then(|l| l.archive)
            })
            .ok_or_else(|| format!("no sha256 pin for `{library}` at {url}"))?;
        // Serve from the store when the lock already pins this exact archive.
        let reuse = !self.accept_changes.contains(library);
        if let Some(locked) = self
            .lock
            .and_then(|l| l.libraries.get(library))
            .filter(|_| reuse)
        {
            if matches!(&locked.origin, LockedOrigin::Url { url: u } if *u == url)
                && locked.archive == Some(expected)
            {
                if let Ok(tree) = store::read(self.root, &locked.tree) {
                    self.stats.store_reads += 1;
                    let manifest = parse_manifest(&tree, library, &locked.version)?;
                    return Ok(Fetched {
                        tree,
                        manifest,
                        origin: locked.origin.clone(),
                        archive: locked.archive,
                        from_store: true,
                    });
                }
            }
        }
        self.stats.network_fetches += 1;
        let bytes = http_get(&url)?;
        let actual = Digest::of(&bytes);
        if actual != expected {
            return Err(format!(
                "archive for `{library}` from {url} has digest {}, but the pin is {}; refusing it",
                render_sha256(&actual),
                render_sha256(&expected)
            ));
        }
        let tree = read_tar_gz(&bytes).map_err(|e| format!("{library} ({url}): {e}"))?;
        let manifest = LibraryManifest::parse(
            tree.manifest()
                .ok_or_else(|| format!("{library} ({url}): archive has no {LIBRARY_MANIFEST}"))?,
        )
        .map_err(|e| format!("{library} ({url}) {LIBRARY_MANIFEST}: {e}"))?;
        if manifest.name != library {
            return Err(format!(
                "archive at {url} contains library `{}`, not `{library}`",
                manifest.name
            ));
        }
        Ok(Fetched {
            tree,
            manifest,
            origin: LockedOrigin::Url { url },
            archive: Some(actual),
            from_store: false,
        })
    }
}

fn changed(locked: &LockedLibrary, fetched: &Fetched) -> String {
    format!(
        "content of `{}` {} changed since it was locked: {} pins {}, the {} now provides {}. \
         Refusing it; if the change is intended, run `anneal libraries update {}`",
        locked.name,
        locked.version,
        anneal_loader::libraries::LOCK_FILE,
        locked.tree,
        if fetched.from_store {
            "store"
        } else {
            "source"
        },
        fetched.tree.digest(),
        locked.name
    )
}

pub fn parse_manifest(
    tree: &LibraryTree,
    library: &str,
    version: &Version,
) -> Result<LibraryManifest, String> {
    let bytes = tree
        .manifest()
        .ok_or_else(|| format!("`{library}` {version} has no {LIBRARY_MANIFEST}"))?;
    let manifest = LibraryManifest::parse(bytes)
        .map_err(|e| format!("`{library}` {version} {LIBRARY_MANIFEST}: {e}"))?;
    if manifest.name != library || &manifest.version != version {
        return Err(format!(
            "`{library}` {version} contains a manifest for `{}` {}; index entries must match \
             the library they claim to be",
            manifest.name, manifest.version
        ));
    }
    Ok(manifest)
}

fn read_limited(path: &Path) -> Result<Vec<u8>, String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_ARCHIVE_BYTES as u64 {
        return Err(format!(
            "{} is larger than {MAX_ARCHIVE_BYTES} bytes",
            path.display()
        ));
    }
    fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))
}

fn http_get(url: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .into();
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("fetching {url}: {e}"))?;
    resp.body_mut()
        .with_config()
        .limit(MAX_ARCHIVE_BYTES as u64)
        .read_to_vec()
        .map_err(|e| format!("reading {url}: {e}"))
}

impl Catalog for Sources<'_> {
    fn versions(&mut self, library: &str) -> Result<Vec<Version>, String> {
        Ok(self.listing(library)?.keys().cloned().collect())
    }

    fn dependencies(
        &mut self,
        library: &str,
        version: &Version,
    ) -> Result<BTreeMap<String, Requirement>, String> {
        Ok(self.fetch(library, version)?.manifest.deps.clone())
    }
}
