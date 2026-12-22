//! Bounded, content-verified persistent cache of evaluated Starlark `BUILD` files.
//!
//! Each cached package entry stores the raw Starlark declarations (`Vec<RawTarget>`)
//! keyed by:
//! - exact workspace root string (so `.bzl` call-site spans never leak stale paths),
//! - exact package path and resolved build file name (`BUILD` vs `BUILD.anneal`),
//! - SHA-256 content digest of the package's build file, and
//! - exact clean workspace-relative paths and SHA-256 content digests of every
//!   `.bzl` file transitively loaded during evaluation (including verified
//!   external library files under `.anneal/libraries/`), plus
//!   `anneal.libraries.lock` whenever an `@alias//` load was resolved.
//!
//! Because validation uses content digests rather than file mtimes, same-length
//! edits, same-tick writes, and `touch -r` timestamp restores cannot produce stale
//! hits. Schema validation (`validate::build_target`) still runs live against the
//! caller's `RuleRegistry`, and package discovery / build-file resolution always
//! run live on disk so dual-file ambiguity, symlinks, nested `anneal.toml`
//! workspaces, `CMakeCache.txt` directories, and added/deleted packages are never
//! masked.
//!
//! Read-only callers open the cache in `ReadOnly` mode and never create directories,
//! write temp files, or mutate existing files. Mutating callers write atomically
//! (temp file + `fs::rename`) only when entries changed, and refuse to follow
//! symlinks for the cache directory or cache file.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anneal_core::Digest;

use crate::build_file::is_build_file_name;
use crate::eval::{RawTarget, RawValue};

const MAGIC: &[u8; 8] = b"ANLC0001";
const CACHE_FILE_NAME: &str = "v1.bin";
const DEFAULT_LOCAL_CACHE_REL: &str = ".anneal/local/load-cache";

/// Hard upper bounds so accelerator state stays small and fast to decode.
const MAX_CACHE_ENTRIES: usize = 4_096;
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PACKAGE_TARGETS: usize = 4_096;
const MAX_BZL_DEPS: usize = 512;
const MAX_ATTRS_PER_TARGET: usize = 256;
const MAX_LIST_ITEMS: usize = 16_384;
const MAX_VALUE_DEPTH: usize = 32;

static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
struct CachedPackage {
    build_file_name: String,
    build_digest: [u8; 32],
    bzl_deps: Vec<(PathBuf, [u8; 32])>,
    targets: Vec<RawTarget>,
}

enum CacheMode {
    /// Strictly zero filesystem writes (used by read-only CLI commands).
    ReadOnly,
    /// Atomic writes under `cache_dir` (used by locked mutating commands).
    ReadWrite(PathBuf),
}

pub(crate) struct PackageLoadCache {
    workspace_root: PathBuf,
    workspace_root_key: String,
    mode: CacheMode,
    entries: BTreeMap<String, CachedPackage>,
    /// Per-session deduplicated SHA-256 cache of `.bzl` files read from disk.
    bzl_digests: HashMap<PathBuf, Option<[u8; 32]>>,
    /// Packages loaded in this invocation (prioritized if bounding eviction runs).
    touched: BTreeSet<String>,
    dirty: bool,
}

impl PackageLoadCache {
    /// Open an existing cache file read-only at `<workspace_root>/.anneal/local/load-cache/v1.bin`.
    /// Performs zero filesystem writes and silently degrades on absence or corruption.
    pub(crate) fn open_read_only(workspace_root: &Path) -> Self {
        let cache_file = workspace_root
            .join(DEFAULT_LOCAL_CACHE_REL)
            .join(CACHE_FILE_NAME);
        Self::open_inner(workspace_root, &cache_file, CacheMode::ReadOnly)
    }

    /// Open (and later atomically update) the cache under `cache_dir`.
    pub(crate) fn open_read_write(workspace_root: &Path, cache_dir: &Path) -> Self {
        let cache_file = cache_dir.join(CACHE_FILE_NAME);
        Self::open_inner(
            workspace_root,
            &cache_file,
            CacheMode::ReadWrite(cache_dir.to_path_buf()),
        )
    }

    fn open_inner(workspace_root: &Path, cache_file: &Path, mode: CacheMode) -> Self {
        let workspace_root_key = workspace_root.to_string_lossy().into_owned();
        // Ignore accelerator state below a redirected workspace directory.
        // The workspace root itself can legitimately be reached via a symlink.
        let cache_path_safe = cache_file
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != workspace_root && dir.starts_with(workspace_root))
            .all(|dir| match dir.symlink_metadata() {
                Ok(meta) => meta.is_dir(),
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
            });
        let (entries, mode) = if cache_path_safe {
            (
                read_cache_file(cache_file, &workspace_root_key).unwrap_or_default(),
                mode,
            )
        } else {
            (BTreeMap::new(), CacheMode::ReadOnly)
        };
        PackageLoadCache {
            workspace_root: workspace_root.to_path_buf(),
            workspace_root_key,
            mode,
            entries,
            bzl_digests: HashMap::new(),
            touched: BTreeSet::new(),
            dirty: false,
        }
    }

    /// Look up a previously evaluated package, verifying exact build-file name,
    /// build-file SHA-256, and every transitive `.bzl` file's SHA-256 on disk.
    pub(crate) fn lookup(
        &mut self,
        package: &str,
        file_name: &str,
        build_digest: Digest,
    ) -> Option<&[RawTarget]> {
        let entry = self.entries.get(package)?;
        if entry.build_file_name != file_name || entry.build_digest != *build_digest.as_bytes() {
            return None;
        }
        for (rel, expected_digest) in &entry.bzl_deps {
            if !is_clean_bzl_rel(rel) {
                return None;
            }
            if bzl_digest_cached(&self.workspace_root, &mut self.bzl_digests, rel)
                != Some(*expected_digest)
            {
                return None;
            }
        }
        self.touched.insert(package.to_owned());
        Some(&entry.targets)
    }

    /// Record a freshly evaluated and schema-validated package (no-op in `ReadOnly` mode).
    pub(crate) fn insert(
        &mut self,
        package: &str,
        file_name: &str,
        build_digest: Digest,
        bzl_deps: &[PathBuf],
        targets: &[RawTarget],
    ) {
        if !matches!(self.mode, CacheMode::ReadWrite(_)) {
            return;
        }
        if !is_clean_package(package)
            || !is_build_file_name(file_name)
            || targets.len() > MAX_PACKAGE_TARGETS
            || bzl_deps.len() > MAX_BZL_DEPS
        {
            return;
        }
        let mut resolved_bzl = Vec::with_capacity(bzl_deps.len());
        for rel in bzl_deps {
            if !is_clean_bzl_rel(rel) {
                return;
            }
            let Some(digest) = self.bzl_digest(rel) else {
                return;
            };
            resolved_bzl.push((rel.clone(), digest));
        }
        self.touched.insert(package.to_owned());
        self.entries.insert(
            package.to_owned(),
            CachedPackage {
                build_file_name: file_name.to_owned(),
                build_digest: *build_digest.as_bytes(),
                bzl_deps: resolved_bzl,
                targets: targets.to_vec(),
            },
        );
        self.dirty = true;
    }

    /// Drop stale entries for packages no longer present in the workspace
    /// (called after a full `load_workspace` scan in `ReadWrite` mode).
    pub(crate) fn retain_packages(&mut self, live_packages: &BTreeSet<String>) {
        if !matches!(self.mode, CacheMode::ReadWrite(_)) {
            return;
        }
        let before = self.entries.len();
        self.entries.retain(|pkg, _| live_packages.contains(pkg));
        if self.entries.len() != before {
            self.dirty = true;
        }
    }

    /// Atomically persist the cache if modified (no-op in `ReadOnly` mode or when clean).
    /// Best-effort: cache I/O failures never fail a load or build.
    pub(crate) fn flush(&mut self) {
        if !self.dirty {
            return;
        }
        let CacheMode::ReadWrite(cache_dir) = &self.mode else {
            return;
        };

        // Enforce entry-count bound, keeping packages from the current session first.
        if self.entries.len() > MAX_CACHE_ENTRIES {
            let mut bounded = BTreeMap::new();
            for pkg in &self.touched {
                if bounded.len() >= MAX_CACHE_ENTRIES {
                    break;
                }
                if let Some(entry) = self.entries.get(pkg) {
                    bounded.insert(pkg.clone(), entry.clone());
                }
            }
            for (pkg, entry) in &self.entries {
                if bounded.len() >= MAX_CACHE_ENTRIES {
                    break;
                }
                bounded.entry(pkg.clone()).or_insert_with(|| entry.clone());
            }
            self.entries = bounded;
        }

        let Some(bytes) = encode_cache(&self.workspace_root_key, &self.entries) else {
            return;
        };
        if bytes.len() > MAX_CACHE_BYTES {
            return;
        }

        if write_atomic_no_symlink(cache_dir, &bytes).is_ok() {
            self.dirty = false;
        }
    }

    fn bzl_digest(&mut self, rel: &Path) -> Option<[u8; 32]> {
        bzl_digest_cached(&self.workspace_root, &mut self.bzl_digests, rel)
    }
}

fn bzl_digest_cached(
    workspace_root: &Path,
    bzl_digests: &mut HashMap<PathBuf, Option<[u8; 32]>>,
    rel: &Path,
) -> Option<[u8; 32]> {
    if let Some(cached) = bzl_digests.get(rel) {
        return *cached;
    }
    let abs = workspace_root.join(rel);
    let digest = fs::read(&abs)
        .ok()
        .map(|bytes| *Digest::of(&bytes).as_bytes());
    bzl_digests.insert(rel.to_path_buf(), digest);
    digest
}

fn write_atomic_no_symlink(cache_dir: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // Refuse to follow a symlink at cache_dir or the target cache file.
    match fs::symlink_metadata(cache_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "load-cache directory is not a regular directory",
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(cache_dir)?;
        }
        Err(e) => return Err(e),
    }

    let final_path = cache_dir.join(CACHE_FILE_NAME);
    if let Ok(meta) = fs::symlink_metadata(&final_path) {
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "load-cache file is not a regular file",
            ));
        }
    }

    let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp = cache_dir.join(format!(
        ".{CACHE_FILE_NAME}.tmp.{}.{nonce}",
        std::process::id()
    ));
    // An existing candidate belongs to somebody else. Never follow, truncate,
    // or unlink it, even if a stale file happens to have our PID and nonce.
    let mut file = fs::File::create_new(&tmp)?;
    if let Err(e) = std::io::Write::write_all(&mut file, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, &final_path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

fn read_cache_file(
    path: &Path,
    expected_workspace_root: &str,
) -> Option<BTreeMap<String, CachedPackage>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_CACHE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    decode_cache(&bytes, expected_workspace_root)
}

fn is_clean_package(package: &str) -> bool {
    if package.is_empty() {
        return true;
    }
    if package.contains(['\\', '\0']) {
        return false;
    }
    Path::new(package)
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
}

fn is_clean_bzl_rel(rel: &Path) -> bool {
    let Some(s) = rel.to_str() else {
        return false;
    };
    // The library lock is recorded like a `.bzl` input: loads through
    // `@alias//` depend on which tree it pins.
    let lock = s == crate::libraries::LOCK_FILE;
    if s.is_empty() || !(s.ends_with(".bzl") || lock) || s.contains(['\\', '\0']) {
        return false;
    }
    rel.components().all(|c| matches!(c, Component::Normal(_)))
}

fn encode_cache(
    workspace_root_key: &str,
    entries: &BTreeMap<String, CachedPackage>,
) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    put_str(&mut body, workspace_root_key)?;
    put_u32(&mut body, entries.len())?;
    for (pkg, entry) in entries {
        put_str(&mut body, pkg)?;
        put_str(&mut body, &entry.build_file_name)?;
        body.extend_from_slice(&entry.build_digest);
        put_u32(&mut body, entry.bzl_deps.len())?;
        for (rel, digest) in &entry.bzl_deps {
            put_str(&mut body, rel.to_str()?)?;
            body.extend_from_slice(digest);
        }
        put_u32(&mut body, entry.targets.len())?;
        for target in &entry.targets {
            put_str(&mut body, &target.kind)?;
            put_str(&mut body, &target.name)?;
            match &target.location {
                Some(loc) => {
                    body.push(1);
                    put_str(&mut body, loc)?;
                }
                None => body.push(0),
            }
            put_u32(&mut body, target.attrs.len())?;
            for (k, v) in &target.attrs {
                put_str(&mut body, k)?;
                put_raw_value(&mut body, v, 0)?;
            }
        }
    }

    let digest = Digest::of(&body);
    let mut out = Vec::with_capacity(MAGIC.len() + 32 + body.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(digest.as_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

fn put_u32(buf: &mut Vec<u8>, value: usize) -> Option<()> {
    let n = u32::try_from(value).ok()?;
    buf.extend_from_slice(&n.to_le_bytes());
    Some(())
}

fn put_str(buf: &mut Vec<u8>, s: &str) -> Option<()> {
    put_u32(buf, s.len())?;
    buf.extend_from_slice(s.as_bytes());
    Some(())
}

fn put_raw_value(buf: &mut Vec<u8>, value: &RawValue, depth: usize) -> Option<()> {
    if depth >= MAX_VALUE_DEPTH {
        return None;
    }
    match value {
        RawValue::String(s) => {
            buf.push(0);
            put_str(buf, s)?;
        }
        RawValue::Int(i) => {
            buf.push(1);
            buf.extend_from_slice(&i.to_le_bytes());
        }
        RawValue::Bool(b) => {
            buf.push(2);
            buf.push(u8::from(*b));
        }
        RawValue::StringList(items) => {
            buf.push(3);
            put_u32(buf, items.len())?;
            for item in items {
                put_str(buf, item)?;
            }
        }
        RawValue::Dict(map) => {
            buf.push(4);
            put_u32(buf, map.len())?;
            for (k, v) in map {
                put_str(buf, k)?;
                put_raw_value(buf, v, depth + 1)?;
            }
        }
    }
    Some(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        let b: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(b))
    }

    fn i64(&mut self) -> Option<i64> {
        let b: [u8; 8] = self.take(8)?.try_into().ok()?;
        Some(i64::from_le_bytes(b))
    }

    fn digest(&mut self) -> Option<[u8; 32]> {
        self.take(32)?.try_into().ok()
    }

    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        let slice = self.take(len)?;
        std::str::from_utf8(slice).ok().map(str::to_owned)
    }

    fn raw_value(&mut self, depth: usize) -> Option<RawValue> {
        if depth >= MAX_VALUE_DEPTH {
            return None;
        }
        match self.u8()? {
            0 => Some(RawValue::String(self.string()?)),
            1 => Some(RawValue::Int(self.i64()?)),
            2 => match self.u8()? {
                0 => Some(RawValue::Bool(false)),
                1 => Some(RawValue::Bool(true)),
                _ => None,
            },
            3 => {
                let len = self.u32()? as usize;
                if len > MAX_LIST_ITEMS {
                    return None;
                }
                let mut items = Vec::with_capacity(len);
                for _ in 0..len {
                    items.push(self.string()?);
                }
                Some(RawValue::StringList(items))
            }
            4 => {
                let len = self.u32()? as usize;
                if len > MAX_LIST_ITEMS {
                    return None;
                }
                let mut map = BTreeMap::new();
                for _ in 0..len {
                    let k = self.string()?;
                    let v = self.raw_value(depth + 1)?;
                    map.insert(k, v);
                }
                Some(RawValue::Dict(map))
            }
            _ => None,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos == self.bytes.len()
    }
}

fn decode_cache(
    bytes: &[u8],
    expected_workspace_root: &str,
) -> Option<BTreeMap<String, CachedPackage>> {
    if bytes.len() < MAGIC.len() + 32 || &bytes[..MAGIC.len()] != MAGIC {
        return None;
    }
    let stored_digest: [u8; 32] = bytes[MAGIC.len()..MAGIC.len() + 32].try_into().ok()?;
    let body = &bytes[MAGIC.len() + 32..];
    if Digest::of(body).as_bytes() != &stored_digest {
        return None;
    }

    let mut r = Reader::new(body);
    let root_key = r.string()?;
    if root_key != expected_workspace_root {
        return None;
    }

    let entry_count = r.u32()? as usize;
    if entry_count > MAX_CACHE_ENTRIES {
        return None;
    }
    let mut entries = BTreeMap::new();
    for _ in 0..entry_count {
        let pkg = r.string()?;
        if !is_clean_package(&pkg) {
            return None;
        }
        let build_file_name = r.string()?;
        if !is_build_file_name(&build_file_name) {
            return None;
        }
        let build_digest = r.digest()?;

        let bzl_count = r.u32()? as usize;
        if bzl_count > MAX_BZL_DEPS {
            return None;
        }
        let mut bzl_deps = Vec::with_capacity(bzl_count);
        for _ in 0..bzl_count {
            let rel = PathBuf::from(r.string()?);
            if !is_clean_bzl_rel(&rel) {
                return None;
            }
            let digest = r.digest()?;
            bzl_deps.push((rel, digest));
        }

        let target_count = r.u32()? as usize;
        if target_count > MAX_PACKAGE_TARGETS {
            return None;
        }
        let mut targets = Vec::with_capacity(target_count);
        for _ in 0..target_count {
            let kind = r.string()?;
            let name = r.string()?;
            let location = match r.u8()? {
                0 => None,
                1 => Some(r.string()?),
                _ => return None,
            };
            let attr_count = r.u32()? as usize;
            if attr_count > MAX_ATTRS_PER_TARGET {
                return None;
            }
            let mut attrs = BTreeMap::new();
            for _ in 0..attr_count {
                let k = r.string()?;
                let v = r.raw_value(0)?;
                attrs.insert(k, v);
            }
            targets.push(RawTarget {
                kind,
                name,
                attrs,
                location,
            });
        }
        entries.insert(
            pkg,
            CachedPackage {
                build_file_name,
                build_digest,
                bzl_deps,
                targets,
            },
        );
    }

    if !r.is_eof() {
        return None;
    }
    Some(entries)
}
