//! Parent-side Unix-socket RPC server for `anneal-rustc-wrapper` (`RUSTC_WRAPPER`).
//!
//! Serves per-crate `rustc` compiler cache lookups and stores directly against
//! Anneal's content-addressed [`Store`] (CAS + `ActionCache`, so `anneal cache gc`
//! automatically retains every cached `.rlib`/`.rmeta`/`.so`/`.d` blob) and
//! optional [`RemoteCache`] (HTTP or GitHub Actions Cache v2).
//!
//! Zero large `.rlib` bytes cross the Unix socket: the wrapper sends tiny JSON
//! metadata messages, and this parent server copies blobs directly between the
//! CAS and the sandbox's `--out-dir` on the host filesystem after strict path
//! containment checks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anneal_action::{Action, ExecutionMode};
use anneal_cas::LinkKind;
use anneal_core::{Digest, DigestHasher};
use anneal_store::{
    CacheTier, EnforcementGrade, ProducerClaim, Provenance, Store, StoredResult, WorkspaceGuard,
};
use serde_json::{json, Value};

use crate::remote::RemoteCache;
use crate::sandbox;
use crate::sandbox_files::Directory;
use crate::test_artifacts::Artifacts;
use crate::trust;

const PLACEHOLDER_CWD: &str = "__ANNEAL_CWD__";
const PLACEHOLDER_OUT_DIR: &str = "__ANNEAL_OUT_DIR__";
const LRU_TOUCH_INTERVAL: Duration = Duration::from_secs(86_400);
/// Match `executor::CLAIM_WAIT_TIMEOUT` so 10-30 concurrent workspaces queued
/// behind `--machine-jobs` coalesce onto one compiler producer instead of
/// timing out into redundant `rustc` invocations at 10s.
const RUSTC_CLAIM_WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const RUSTC_CLAIM_HOLD_MAX: Duration = Duration::from_secs(120);

static SOCKET_NONCE: AtomicU64 = AtomicU64::new(0);

/// Per-run statistics for the `anneal-rustc-wrapper` compiler cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RustcCacheStats {
    pub hits: u64,
    /// Subset of hits for declared vendor macro consumers during selected tests.
    pub vendor_test_hits: u64,
    /// Subset of hits for workspace libraries and build script executables.
    pub workspace_test_hits: u64,
    pub remote_hits: u64,
    /// Cache lookups satisfied by a peer after an initial local miss.
    pub peer_reuses: u64,
    pub misses: u64,
    pub stores: u64,
    pub skipped: u64,
    pub cow_clones: u64,
    /// Logical bytes copied on compiler hits when CoW is unavailable.
    pub copied_bytes: u64,
    /// Logical bytes restored from verified private files on compiler hits.
    pub reused_bytes: u64,
    /// Logical bytes served from the shared read-only compiler view.
    pub shared_bytes: u64,
    /// Byte-identical macro consumer outputs replaced after compilation.
    pub shared_artifacts: u64,
}

#[derive(Default)]
pub(crate) struct RustcCacheStatsInner {
    pub hits: AtomicU64,
    pub vendor_test_hits: AtomicU64,
    pub workspace_test_hits: AtomicU64,
    pub remote_hits: AtomicU64,
    pub peer_reuses: AtomicU64,
    pub misses: AtomicU64,
    pub stores: AtomicU64,
    pub skipped: AtomicU64,
    pub cow_clones: AtomicU64,
    pub copied_bytes: AtomicU64,
    pub reused_bytes: AtomicU64,
    pub shared_bytes: AtomicU64,
    pub shared_artifacts: AtomicU64,
}

impl RustcCacheStatsInner {
    pub fn snapshot(&self) -> RustcCacheStats {
        RustcCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            vendor_test_hits: self.vendor_test_hits.load(Ordering::Relaxed),
            workspace_test_hits: self.workspace_test_hits.load(Ordering::Relaxed),
            remote_hits: self.remote_hits.load(Ordering::Relaxed),
            peer_reuses: self.peer_reuses.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            stores: self.stores.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
            cow_clones: self.cow_clones.load(Ordering::Relaxed),
            copied_bytes: self.copied_bytes.load(Ordering::Relaxed),
            reused_bytes: self.reused_bytes.load(Ordering::Relaxed),
            shared_bytes: self.shared_bytes.load(Ordering::Relaxed),
            shared_artifacts: self.shared_artifacts.load(Ordering::Relaxed),
        }
    }
}

/// Sandbox wiring for one active `RUSTC_WRAPPER` session.
#[derive(Debug, Clone)]
pub(crate) struct RustcCacheMount {
    /// Host path to the `anneal-rustc-wrapper` binary.
    pub wrapper_host_path: PathBuf,
    /// Path the wrapper sees inside the sandbox (`RUSTC_WRAPPER`).
    pub wrapper_guest_path: PathBuf,
    pub socket: Option<SocketPaths>,
    /// Guest sandbox workspace root (`ANNEAL_RUSTC_SANDBOX_ROOT`).
    pub sandbox_root_guest: PathBuf,
    /// Non-system files the loader needs to start the wrapper, exposed
    /// read-only at their host paths ([`wrapper_runtime_closure`]).
    pub runtime_closure: Arc<[PathBuf]>,
    /// Pinned Rust toolchain identity (`ANNEAL_RUSTC_IDENTITY`).
    pub rustc_identity: String,
    pub compiler_context: String,
    pub macro_context: String,
    pub vendor_macro_context: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SocketPaths {
    pub allow_cache: bool,
    pub host: PathBuf,
    pub guest: PathBuf,
}

type Candidates = Arc<Mutex<BTreeSet<PathBuf>>>;

/// Accept only hashed library names under Cargo's standard target layouts.
/// Never resolve a guest-supplied path against the host filesystem here.
fn library_relative(guest: &str, cwd: &Path) -> Option<PathBuf> {
    let relative = Path::new(guest).strip_prefix(cwd).ok()?;
    let (name, ext) = relative.file_name()?.to_str()?.rsplit_once('.')?;
    let (krate, hash) = name.strip_prefix("lib")?.rsplit_once('-')?;
    if !matches!(ext, "rlib" | "rmeta")
        || krate.is_empty()
        || !krate.chars().all(|c| c.is_alphanumeric() || c == '_')
        || hash.len() != 16
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let parent = relative.parent()?.to_str()?;
    let parts: Vec<_> = parent.split('/').collect();
    match parts.as_slice() {
        ["target", "debug" | "release", "deps"] => {}
        ["target", "debug" | "release", "build", package, unit, "out"]
            if *unit == hash
                && !package.is_empty()
                && package
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-')) => {}
        _ => return None,
    }
    Some(relative.to_owned())
}

fn share_outputs(cas: &anneal_cas::Cas, cwd: &Path, paths: &BTreeSet<PathBuf>) -> u64 {
    if paths.is_empty() || !cas.supports_sharing(cwd) {
        return 0;
    }
    paths
        .iter()
        .filter(|path| {
            let file = cwd.join(path);
            let Some(parent) = file.parent() else {
                return false;
            };
            // The command has exited and the warm owner lock is still held.
            // Reject symlinks at every level, including the artifact itself.
            fs::canonicalize(parent).is_ok_and(|p| p == parent)
                && cas.dedup_artifact(&file).unwrap_or(false)
        })
        .count() as u64
}

/// Active per-action `RUSTC_WRAPPER` Unix socket server. Shuts down and unlinks
/// the socket automatically when dropped.
pub(crate) struct RustcCacheSession {
    mount: RustcCacheMount,
    host_cwd: PathBuf,
    candidates: Option<Candidates>,
    permit_failed: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RustcCacheSession {
    pub fn permit_failed(&self) -> bool {
        self.permit_failed.load(Ordering::Acquire)
    }

    pub fn share_outputs(&self, cas: &anneal_cas::Cas, stats: &RustcCacheStatsInner) {
        let Some(candidates) = &self.candidates else {
            return;
        };
        if let Ok(paths) = candidates.lock() {
            if fs::canonicalize(&self.host_cwd).is_ok_and(|cwd| cwd == self.host_cwd) {
                stats.shared_artifacts.fetch_add(
                    share_outputs(cas, &self.host_cwd, &paths),
                    Ordering::Relaxed,
                );
            }
        }
    }

    pub fn mount(&self) -> &RustcCacheMount {
        &self.mount
    }
}

impl Drop for RustcCacheSession {
    fn drop(&mut self) {
        let Some(socket) = &self.mount.socket else {
            return;
        };
        self.shutdown.store(true, Ordering::SeqCst);
        // Poke listener to unblock `accept()` immediately.
        let _ = UnixStream::connect(&socket.host);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&socket.host);
    }
}

/// Whether `action` is eligible for `anneal-rustc-wrapper` compiler caching.
pub fn is_eligible(action: &Action) -> bool {
    matches!(action.execution_mode(), ExecutionMode::Sealed)
        && action.fetch_url().is_none()
        && action.oci_spec().is_none()
        && action.zip_extract_spec().is_none()
        && action.toolchains().contains_key("rust")
        // Cargo invokes clippy-driver as a workspace wrapper around rustc.
        // Its argv and diagnostics cannot use the ordinary rustc cache.
        && !action.name().starts_with("cargo_workspace clippy ")
        && (action.env().get("CARGO_INCREMENTAL").map(String::as_str) == Some("0")
            || crate::test_compile::selected(action))
}

/// Locate the `anneal-rustc-wrapper` binary on disk.
///
/// Checks `ANNEAL_RUSTC_WRAPPER`, sibling of `current_exe()`, and parent-of-sibling
/// (`target/debug/deps/<test>` → `target/debug/anneal-rustc-wrapper`).
pub fn resolve_wrapper_binary() -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &Path| {
        fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if let Ok(explicit) = std::env::var("ANNEAL_RUSTC_WRAPPER") {
        let p = PathBuf::from(explicit.trim());
        if executable(&p) {
            return Some(fs::canonicalize(&p).unwrap_or(p));
        }
    }
    let exe = std::env::current_exe().ok()?;
    let mut cur = exe.parent();
    // Walk up to 5 ancestor directories to handle installed bin dirs, classic
    // `target/<profile>/deps/<test>`, and Cargo's new `target/<profile>/build/<pkg>/<hash>/out/<test>`.
    for _ in 0..5 {
        let Some(dir) = cur else { break };
        let candidate = dir.join("anneal-rustc-wrapper");
        if executable(&candidate) {
            return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
        cur = dir.parent();
    }
    None
}

fn macro_context(action: &Action, guest_cwd: &Path, include: impl Fn(&Path) -> bool) -> String {
    let mut context = DigestHasher::new();
    if crate::test_compile::selected(action) {
        // Both Cargo invocations and all case filters share the same compiler
        // inputs. Keep full macro invalidation on each source edit.
        context.update(anneal_action::tool_input_digest(action, |_| true).as_bytes());
    } else if action.has_interleaved_mutation()
        && action.env().contains_key("ANNEAL_CARGO_BUILD_EPOCH")
    {
        context.update(b"anneal-cargo-inputs-v1\0");
        context.update(crate::executor::warm_dir_key(action).as_bytes());
        context.update(anneal_action::tool_input_digest(action, include).as_bytes());
    } else {
        context.update(anneal_action::action_digest(action).as_bytes());
    }
    context.update(guest_cwd.as_os_str().as_encoded_bytes());
    context.finalize().to_hex()
}

pub(crate) struct MacroInputs(BTreeSet<PathBuf>);

impl MacroInputs {
    pub(crate) fn from_action(action: &Action) -> Option<Self> {
        serde_json::from_str(
            action
                .env()
                .get("ANNEAL_VENDOR_MACRO_INPUTS")
                .or_else(|| action.env().get("ANNEAL_PROC_MACRO_INPUTS"))?,
        )
        .ok()
        .map(Self)
    }

    pub(crate) fn covers(&self, path: &Path) -> bool {
        self.0.contains(path)
            || path.starts_with("vendor")
            || path.starts_with(".cargo")
            || matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("Cargo.toml" | "Cargo.lock" | "build.rs" | "BUILD" | "BUILD.anneal")
            )
    }
}

fn workspace_macro_context(action: &Action, guest_cwd: &Path, full: &str) -> String {
    if action.env().contains_key("ANNEAL_PROC_MACRO_INPUTS") {
        if let Some(inputs) = MacroInputs::from_action(action) {
            return macro_context(action, guest_cwd, |path| inputs.covers(path));
        }
    }
    full.to_owned()
}

fn vendor_macro_context(action: &Action, guest_cwd: &Path) -> Option<String> {
    // A single context applies to all consumers unless only vendors
    // opted in. Absence of a valid declaration keeps full tracking.
    action.env().get("ANNEAL_VENDOR_MACRO_INPUTS")?;
    let inputs = MacroInputs::from_action(action)?;
    if crate::test_compile::selected(action) && action.env().contains_key("ANNEAL_TEST_VENDOR_LIBS")
    {
        // A declaration only narrows the vendor consumer. Keep all
        // non-Rust inputs, even undeclared fixtures, in this local key.
        let digest = anneal_action::tool_input_digest(action, |path| {
            inputs.covers(path) || path.extension().is_none_or(|ext| ext != "rs")
        });
        let mut hash = DigestHasher::new();
        hash.update(b"anneal-test-vendor-libs-v1\0");
        hash.update(digest.as_bytes());
        if action.env().contains_key("ANNEAL_TEST_DEPENDENCIES") {
            // A new module path can make an existing mod declaration
            // ambiguous even though every file in the old .d still matches.
            for input in action.inputs().values() {
                hash.update(input.path.as_os_str().as_encoded_bytes());
                hash.update(&[0]);
            }
        }
        hash.update(guest_cwd.as_os_str().as_encoded_bytes());
        return Some(hash.finalize().to_hex());
    }
    Some(macro_context(action, guest_cwd, |path| inputs.covers(path)))
}

pub(crate) fn wrapper_guest_path(host: &Path) -> PathBuf {
    if cfg!(target_os = "linux") {
        PathBuf::from("/tmp/.anneal-rustc-wrapper")
    } else {
        host.to_owned()
    }
}

/// The files outside the platform's system library roots that the dynamic
/// loader opens to start the wrapper.
///
/// A wrapper built inside `nix develop` links `/nix/store` libraries: macOS
/// `libiconv`, and on Linux the Nix glibc loader (`PT_INTERP`) and its
/// libraries. When the project toolchain is not the Nix manifest, none of
/// those paths is inside the sandbox and Cargo cannot start the wrapper. The
/// sandbox exposes exactly these files read-only. System libraries are
/// excluded: Seatbelt already allows `/usr/lib` and `/System`, and the Linux
/// sandbox mounts the standard loader roots for the wrapper.
///
/// Parsing is limited to load commands and the dynamic section. Nothing is
/// executed. A dependency that cannot be resolved is left out, so the loader
/// reports it as before.
pub(crate) fn wrapper_runtime_closure(binary: &Path) -> Arc<[PathBuf]> {
    type Memo = Mutex<BTreeMap<(PathBuf, String), Arc<[PathBuf]>>>;
    static MEMO: std::sync::OnceLock<Memo> = std::sync::OnceLock::new();
    let key = (binary.to_owned(), loader::stat_key(binary));
    let memo = MEMO.get_or_init(Default::default);
    if let Some(hit) = memo.lock().ok().and_then(|m| m.get(&key).cloned()) {
        return hit;
    }
    let closure: Arc<[PathBuf]> = loader::closure(binary).into();
    if let Ok(mut memo) = memo.lock() {
        memo.insert(key, closure.clone());
    }
    closure
}

/// Minimal Mach-O and ELF readers for [`wrapper_runtime_closure`].
mod loader {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Bound the walk; a Nix glibc closure has a handful of files.
    const MAX_FILES: usize = 256;
    const MAX_HEADER: usize = 4 << 20;
    const MAX_FILE: usize = 64 << 20;

    pub(super) fn stat_key(path: &Path) -> String {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path)
            .map(|m| {
                format!(
                    "{}:{}:{}:{}.{}",
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec()
                )
            })
            .unwrap_or_default()
    }

    pub(super) fn is_system(path: &Path) -> bool {
        let roots: &[&str] = if cfg!(target_os = "macos") {
            &["/usr/lib", "/System"]
        } else {
            &["/lib", "/lib64", "/usr/lib", "/usr/lib64"]
        };
        roots.iter().any(|root| path.starts_with(root))
    }

    pub(super) fn closure(binary: &Path) -> Vec<PathBuf> {
        let mut found = BTreeSet::new();
        let mut queue = vec![(binary.to_owned(), Vec::<PathBuf>::new())];
        let executable_dir = binary.parent().unwrap_or(Path::new("/")).to_owned();
        let mut seen = BTreeSet::new();
        while let Some((image, inherited)) = queue.pop() {
            if !seen.insert(image.clone()) || seen.len() > MAX_FILES {
                continue;
            }
            let Some(bytes) = read_image(&image) else {
                continue;
            };
            let deps = if let Some(macho) = macho(&bytes) {
                macho.resolve(&image, &executable_dir, &inherited)
            } else if let Some(elf) = elf(&bytes) {
                elf.resolve(&image, &inherited)
            } else {
                continue;
            };
            for (dep, rpaths) in deps {
                if !is_system(&dep) {
                    found.insert(dep.clone());
                    queue.push((dep, rpaths));
                }
            }
        }
        found.into_iter().collect()
    }

    /// The whole file (ELF reads its dynamic section wherever it lies), or
    /// for a universal Mach-O the head of the host slice.
    fn read_image(path: &Path) -> Option<Vec<u8>> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = fs::File::open(path).ok()?;
        let mut magic = [0u8; 8];
        file.read_exact(&mut magic).ok()?;
        let mut limit = MAX_FILE;
        let mut start = 0u64;
        if matches!(u32be(&magic, 0)?, 0xcafe_babe | 0xcafe_babf) {
            let fat64 = u32be(&magic, 0)? == 0xcafe_babf;
            let width = if fat64 { 32 } else { 20 };
            let mut table = vec![0u8; u32be(&magic, 4)?.min(64) as usize * width];
            file.read_exact(&mut table).ok()?;
            let host: u32 = if cfg!(target_arch = "aarch64") {
                0x0100_000c
            } else {
                0x0100_0007
            };
            start = table.chunks(width).find_map(|arch| {
                (u32be(arch, 0)? == host).then(|| {
                    if fat64 {
                        Some(u64::from_be_bytes(arch.get(8..16)?.try_into().ok()?))
                    } else {
                        u32be(arch, 8).map(u64::from)
                    }
                })?
            })?;
            limit = MAX_HEADER;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        file.take(limit as u64).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    fn u16le(b: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
    }
    fn u32le(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }
    fn u32be(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }
    fn u64le(b: &[u8], at: usize) -> Option<u64> {
        Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
    }
    fn cstr(b: &[u8], at: usize) -> Option<String> {
        let tail = b.get(at..)?;
        let end = tail.iter().position(|&c| c == 0)?;
        String::from_utf8(tail[..end].to_vec()).ok()
    }

    pub(super) struct MachO {
        pub dylibs: Vec<String>,
        pub rpaths: Vec<String>,
    }

    /// Load commands of a 64-bit Mach-O image (a thin file or a slice).
    pub(super) fn macho(header: &[u8]) -> Option<MachO> {
        if u32le(header, 0)? != 0xfeed_facf {
            return None;
        }
        let commands = u32le(header, 16)?;
        let mut out = MachO {
            dylibs: Vec::new(),
            rpaths: Vec::new(),
        };
        let mut at = 32usize;
        for _ in 0..commands {
            let kind = u32le(header, at)?;
            let len = u32le(header, at + 4)? as usize;
            if len < 8 {
                return None;
            }
            let command = header.get(at..at + len)?;
            match kind {
                // LC_LOAD_DYLIB, LC_LOAD_WEAK_DYLIB, LC_REEXPORT_DYLIB,
                // LC_LAZY_LOAD_DYLIB, LC_LOAD_UPWARD_DYLIB
                0xc | 0x8000_0018 | 0x8000_001f | 0x20 | 0x8000_0023 => {
                    out.dylibs.push(cstr(command, u32le(command, 8)? as usize)?);
                }
                // LC_RPATH
                0x8000_001c => out.rpaths.push(cstr(command, u32le(command, 8)? as usize)?),
                _ => {}
            }
            at += len;
        }
        Some(out)
    }

    impl MachO {
        fn resolve(
            &self,
            image: &Path,
            executable_dir: &Path,
            inherited: &[PathBuf],
        ) -> Vec<(PathBuf, Vec<PathBuf>)> {
            let loader_dir = image.parent().unwrap_or(Path::new("/"));
            let expand = |path: &str| -> PathBuf {
                if let Some(rest) = path.strip_prefix("@loader_path") {
                    loader_dir.join(rest.trim_start_matches('/'))
                } else if let Some(rest) = path.strip_prefix("@executable_path") {
                    executable_dir.join(rest.trim_start_matches('/'))
                } else {
                    PathBuf::from(path)
                }
            };
            // dyld searches the rpaths of every image in the load chain.
            let mut rpaths: Vec<PathBuf> = self.rpaths.iter().map(|r| expand(r)).collect();
            rpaths.extend(inherited.iter().cloned());
            self.dylibs
                .iter()
                .filter_map(|name| {
                    let path = match name.strip_prefix("@rpath/") {
                        Some(rest) => rpaths
                            .iter()
                            .map(|dir| dir.join(rest))
                            .find(|path| path.is_file())?,
                        None => expand(name),
                    };
                    // System dylibs live in the shared cache, not on disk.
                    (is_system(&path) || path.is_file()).then(|| (path, rpaths.clone()))
                })
                .collect()
        }
    }

    pub(super) struct Elf {
        pub interpreter: Option<String>,
        pub needed: Vec<String>,
        pub rpath: Vec<String>,
        pub runpath: Vec<String>,
    }

    /// `PT_INTERP` and the dynamic section of a little-endian ELF64 file.
    pub(super) fn elf(bytes: &[u8]) -> Option<Elf> {
        if bytes.get(..4)? != b"\x7fELF" || bytes.get(4)? != &2 || bytes.get(5)? != &1 {
            return None;
        }
        let phoff = u64le(bytes, 32)? as usize;
        let phentsize = u16le(bytes, 54)? as usize;
        let phnum = u16le(bytes, 56)? as usize;
        let mut out = Elf {
            interpreter: None,
            needed: Vec::new(),
            rpath: Vec::new(),
            runpath: Vec::new(),
        };
        let mut loads = Vec::new();
        let mut dynamic = None;
        for i in 0..phnum.min(256) {
            let ph = phoff + i * phentsize;
            let (kind, offset) = (u32le(bytes, ph)?, u64le(bytes, ph + 8)? as usize);
            let (vaddr, filesz) = (u64le(bytes, ph + 16)?, u64le(bytes, ph + 32)?);
            match kind {
                1 => loads.push((vaddr, filesz, offset)),
                2 => dynamic = Some((offset, filesz as usize)),
                3 => out.interpreter = cstr(bytes, offset),
                _ => {}
            }
        }
        let Some((offset, size)) = dynamic else {
            return Some(out);
        };
        let mut strtab = None;
        let mut entries = Vec::new();
        for at in (offset..offset + size).step_by(16) {
            let (tag, value) = (u64le(bytes, at)?, u64le(bytes, at + 8)?);
            match tag {
                0 => break,
                5 => strtab = Some(value),
                1 | 15 | 29 => entries.push((tag, value)),
                _ => {}
            }
        }
        let strtab = strtab.and_then(|address| {
            loads.iter().find_map(|&(vaddr, filesz, offset)| {
                (address >= vaddr && address < vaddr + filesz)
                    .then(|| (address - vaddr) as usize + offset)
            })
        })?;
        for (tag, value) in entries {
            let text = cstr(bytes, strtab + value as usize)?;
            match tag {
                1 => out.needed.push(text),
                15 => out.rpath.extend(text.split(':').map(str::to_owned)),
                _ => out.runpath.extend(text.split(':').map(str::to_owned)),
            }
        }
        Some(out)
    }

    impl Elf {
        /// `inherited` carries `DT_RPATH` entries of the loading objects,
        /// which glibc also searches unless the object has `DT_RUNPATH`.
        fn resolve(&self, image: &Path, inherited: &[PathBuf]) -> Vec<(PathBuf, Vec<PathBuf>)> {
            let origin = image.parent().unwrap_or(Path::new("/"));
            let expand = |dir: &String| {
                PathBuf::from(
                    dir.replace("${ORIGIN}", &origin.to_string_lossy())
                        .replace("$ORIGIN", &origin.to_string_lossy()),
                )
            };
            let mut rpath: Vec<PathBuf> = Vec::new();
            if self.runpath.is_empty() {
                rpath.extend(self.rpath.iter().map(expand));
                rpath.extend(inherited.iter().cloned());
            }
            let runpath: Vec<PathBuf> = self.runpath.iter().map(expand).collect();
            let interpreter = self.interpreter.as_ref().map(PathBuf::from);
            // A non-system loader (Nix glibc) searches its own directory
            // where a distribution loader searches /lib and /usr/lib.
            let loader_dir = interpreter
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            let mut out: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
            if let Some(interpreter) = interpreter.as_ref().filter(|p| p.is_file()) {
                out.push((interpreter.clone(), Vec::new()));
            }
            for name in &self.needed {
                let found = if name.contains('/') {
                    Some(expand(name)).filter(|p| p.is_file())
                } else {
                    rpath
                        .iter()
                        .chain(&runpath)
                        .chain(loader_dir.iter())
                        .map(|dir| dir.join(name))
                        .find(|p| p.is_file())
                };
                if let Some(found) = found {
                    out.push((found, rpath.clone()));
                }
            }
            out
        }
    }
}

/// Start a per-action Unix-socket compiler cache server if `action` is eligible
/// and `anneal-rustc-wrapper` is available.
#[allow(clippy::too_many_arguments)]
pub(crate) fn start_session(
    action: &Action,
    wrapper_host_path: PathBuf,
    host_cwd: &Path,
    guest_cwd: &Path,
    transient_root: bool,
    allow_cache: bool,
    machine_jobs: Option<std::num::NonZeroUsize>,
    store: Store,
    guard: WorkspaceGuard,
    remote: Option<RemoteCache>,
    require_enforced: bool,
    artifacts: Option<Artifacts>,
    stats: Arc<RustcCacheStatsInner>,
) -> Option<RustcCacheSession> {
    let rust_tc = action.toolchains().get("rust")?;
    let compiler_context = macro_context(action, guest_cwd, |_| true);
    let mut session = RustcCacheSession {
        host_cwd: host_cwd.to_owned(),
        mount: RustcCacheMount {
            wrapper_guest_path: wrapper_guest_path(&wrapper_host_path),
            runtime_closure: wrapper_runtime_closure(&wrapper_host_path),
            wrapper_host_path,
            socket: None,
            sandbox_root_guest: guest_cwd.to_path_buf(),
            // Ordinary crates can skip macro-context hashing altogether.
            // Partition the compiler identity itself, including K1 manifests.
            rustc_identity: match action.execution_profile() {
                None => rust_tc.identity().to_owned(),
                Some(profile) => format!(
                    "anneal-profile-v1:{}:{}",
                    profile.to_hex(),
                    rust_tc.identity()
                ),
            },
            macro_context: workspace_macro_context(action, guest_cwd, &compiler_context),
            compiler_context,
            vendor_macro_context: vendor_macro_context(action, guest_cwd),
        },
        permit_failed: Default::default(),
        shutdown: Arc::new(AtomicBool::new(false)),
        handle: None,
        candidates: None,
    };
    let allow_cache =
        allow_cache && std::env::var("ANNEAL_RUSTC_CACHE").ok().as_deref() != Some("0");
    let host_probed = action.toolchains().values().any(|t| t.is_host_probed());

    // Keep socket path short (< 40 bytes) to respect macOS's 104-byte `sun_path` limit.
    let nonce = SOCKET_NONCE.fetch_add(1, Ordering::Relaxed);
    let socket_host_path = PathBuf::from(format!("/tmp/an-rc-{}-{nonce}.sock", std::process::id()));
    let _ = fs::remove_file(&socket_host_path);
    let Ok(listener) = UnixListener::bind(&socket_host_path) else {
        return Some(session);
    };
    session.mount.socket = Some(SocketPaths {
        allow_cache,
        guest: if cfg!(target_os = "linux") {
            PathBuf::from("/tmp/.anneal-rustc.sock")
        } else {
            socket_host_path.clone()
        },
        host: socket_host_path,
    });

    let grade = sandbox::sealed_enforcement_grade();
    let tier = if !host_probed && grade == EnforcementGrade::Enforced {
        CacheTier::Promotable
    } else {
        CacheTier::Local
    };
    let entry_provenance = Provenance {
        platform: trust::host_platform(),
        grade,
        tier,
        warm_state: false,
    };

    if action.has_interleaved_mutation()
        && action
            .state_owner()
            .is_some_and(|state| state.paths.iter().any(|p| p == Path::new("target")))
        && std::env::var("ANNEAL_DEDUP_MACRO_OUTPUTS").as_deref() == Ok("1")
    {
        session.candidates = Some(Default::default());
    }
    let ctx = Arc::new(ServerCtx {
        allow_cache,
        transient_root,
        machine_jobs,
        permit_failed: Arc::clone(&session.permit_failed),
        shutdown: Arc::clone(&session.shutdown),
        candidates: session.candidates.clone(),
        host_cwd: host_cwd.to_path_buf(),
        guest_cwd: guest_cwd.to_path_buf(),
        store,
        guard,
        remote,
        require_enforced,
        entry_provenance,
        artifacts,
        stats,
    });
    let sd = Arc::clone(&session.shutdown);
    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            if sd.load(Ordering::SeqCst) {
                break;
            }
            let Ok(stream) = stream else { continue };
            let c = Arc::clone(&ctx);
            thread::spawn(move || {
                let _ = handle_connection(stream, &c);
            });
        }
    });

    session.handle = Some(handle);
    Some(session)
}

struct ServerCtx {
    allow_cache: bool,
    /// The guest sees a host path allocated for this run only.
    transient_root: bool,
    machine_jobs: Option<std::num::NonZeroUsize>,
    permit_failed: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    candidates: Option<Candidates>,
    host_cwd: PathBuf,
    guest_cwd: PathBuf,
    store: Store,
    guard: WorkspaceGuard,
    remote: Option<RemoteCache>,
    require_enforced: bool,
    entry_provenance: Provenance,
    artifacts: Option<Artifacts>,
    stats: Arc<RustcCacheStatsInner>,
}

/// The wrapper marks a key `bound` when it hashes a value containing the
/// sandbox root. In a transient root such a lookup cannot hit and its entry
/// can never be read, so neither waits on a producer claim or writes blobs.
fn unshareable(req: &Value, ctx: &ServerCtx) -> bool {
    ctx.transient_root && req.get("bound").and_then(Value::as_bool) == Some(true)
}

fn bypass(ctx: &ServerCtx) -> Value {
    ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
    json!({ "ok": false, "bypass": true })
}

fn manifest_cache_key(k1: &str) -> Digest {
    Digest::of(format!("anneal-rustc-manifest-v1:{k1}").as_bytes())
}

fn entry_cache_key(k2: &str) -> Digest {
    Digest::of(format!("anneal-rustc-entry-v1:{k2}").as_bytes())
}

fn handle_connection(mut stream: UnixStream, ctx: &ServerCtx) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let req: Value = match serde_json::from_str(&line) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    if op == "compile" {
        // The wrapper keeps the socket open only while rustc is executing.
        // A disconnect, kill or session shutdown releases the slot.
        let stopped = || crate::is_cancelled() || ctx.shutdown.load(Ordering::Acquire);
        let slot = crate::budget::Pool::Rustc
            .acquire(&ctx.guard, ctx.machine_jobs, stopped)
            .inspect_err(|_| ctx.permit_failed.store(true, Ordering::Release))?;
        stream.write_all(b"{\"ok\":true}\n")?;
        if slot.is_none() {
            return Ok(());
        }
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        while !stopped() {
            match reader.read(&mut [0]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                _ => break,
            }
        }
        return Ok(());
    }
    // A cold verification session can grant permits, never access the cache.
    if !ctx.allow_cache {
        return Ok(());
    }
    let debug = std::env::var("ANNEAL_RUSTC_CACHE_DEBUG").ok().as_deref() == Some("1");
    let mut claim = None;
    let resp = match op {
        "skipped" => {
            ctx.stats.skipped.fetch_add(1, Ordering::Relaxed);
            if let (Some(queue), Some(files)) = (&ctx.candidates, req["artifacts"].as_array()) {
                if let Ok(mut paths) = queue.lock() {
                    for file in files.iter().take(2) {
                        if let Some(path) = file
                            .as_str()
                            .and_then(|s| library_relative(s, &ctx.guest_cwd))
                        {
                            paths.insert(path);
                        }
                    }
                }
            }
            json!({ "ok": true })
        }
        "manifest" => handle_manifest(&req, ctx, &mut claim),
        "fetch" => handle_fetch(&req, ctx, &mut claim),
        "store" => handle_store(&req, ctx),
        _ => json!({ "ok": false }),
    };
    if debug {
        eprintln!("[rustc-cache] op={op} req={req} resp={resp}");
    }
    let mut bytes = serde_json::to_vec(&resp).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    stream.flush()?;
    // On a miss, the wrapper keeps this connection open until its separate
    // Store RPC completes. EOF covers errors, early exits and SIGKILL alike,
    // while periodic read timeouts release the claim promptly on cancellation
    // or session shutdown. A hit never holds a claim while rustc is running.
    if claim.is_some() && resp["ok"] == false {
        let stopped = || crate::is_cancelled() || ctx.shutdown.load(Ordering::Acquire);
        let deadline = std::time::Instant::now() + RUSTC_CLAIM_HOLD_MAX;
        stream.set_read_timeout(Some(Duration::from_millis(250)))?;
        while !stopped() && std::time::Instant::now() < deadline {
            match reader.read(&mut [0]) {
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                _ => break,
            }
        }
    }
    Ok(())
}

/// Fast path is lock-free. Only a miss competes to produce this key. Always
/// recheck under the claim, including when a peer finished just before we
/// tried to lock. A timeout or filesystem error permits redundant work.
fn lookup_or_claim<T>(
    ctx: &ServerCtx,
    key: &Digest,
    local_only: bool,
    claim: &mut Option<ProducerClaim>,
    metadata_name: &str,
    parse: impl Fn(&[u8]) -> Option<T>,
) -> Option<(StoredResult, T, bool)> {
    // get() hashes exactly the metadata bytes we parse. Keep the full
    // artifact preflight before writing any part of a compiler hit.
    let decode = |stored: &StoredResult| {
        let bytes = ctx
            .store
            .cas()
            .get(stored.outputs.get(metadata_name)?)
            .ok()??;
        parse(&bytes)
    };
    let local = || {
        let stored = ctx.store.actions().lookup(key).ok()??;
        if !provenance_ok(&stored, ctx.require_enforced) {
            return None;
        }
        let metadata = decode(&stored)?;
        for (name, digest) in &stored.outputs {
            if name != metadata_name && !ctx.store.cas().has_verified(digest).ok()? {
                return None;
            }
        }
        Some((stored, metadata))
    };
    if let Some((stored, metadata)) = local() {
        return Some((stored, metadata, false));
    }
    let stopped = || crate::is_cancelled() || ctx.shutdown.load(Ordering::Acquire);
    let ready = || {
        let Ok(Some(stored)) = ctx.store.actions().lookup(key) else {
            return false;
        };
        provenance_ok(&stored, ctx.require_enforced)
    };
    *claim = ctx
        .guard
        .claim_producer_for_action(key, key, RUSTC_CLAIM_WAIT_TIMEOUT, stopped, ready)
        .ok();
    if stopped() {
        *claim = None;
        return None;
    }
    if let Some((stored, metadata)) = local() {
        // Let other waiters restore in parallel with this one.
        *claim = None;
        ctx.stats.peer_reuses.fetch_add(1, Ordering::Relaxed);
        return Some((stored, metadata, false));
    }
    if local_only || ctx.store.actions().is_quarantined(key).unwrap_or(true) {
        return None;
    }
    let stored = ctx
        .remote
        .as_ref()?
        .fetch_stored_result(key, ctx.store.cas(), ctx.require_enforced)
        .ok()??;
    let metadata = decode(&stored)?;
    ctx.guard.actions().insert(key, &stored).ok()?;
    *claim = None;
    Some((stored, metadata, true))
}

fn local_test_key(key: &str) -> bool {
    key.starts_with("vendor-test:") || key.starts_with("workspace-test:")
}

fn handle_manifest(req: &Value, ctx: &ServerCtx, claim: &mut Option<ProducerClaim>) -> Value {
    let Some(k1) = req.get("k1").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    if unshareable(req, ctx) {
        return bypass(ctx);
    }
    let key = manifest_cache_key(k1);
    if let Some((_, paths, _)) =
        lookup_or_claim(ctx, &key, local_test_key(k1), claim, "manifest", |bytes| {
            serde_json::from_slice::<Vec<String>>(bytes).ok()
        })
    {
        ctx.store.actions().touch_if_older(&key, LRU_TOUCH_INTERVAL);
        return json!({ "ok": true, "dep_paths": paths });
    }
    ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
    json!({ "ok": false })
}

fn handle_fetch(req: &Value, ctx: &ServerCtx, claim: &mut Option<ProducerClaim>) -> Value {
    let Some(k2) = req.get("k2").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(guest_out_dir) = req.get("out_dir").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(guest_cwd) = req.get("cwd").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(host_out_dir) = translate_sandbox_path(guest_out_dir, &ctx.guest_cwd, &ctx.host_cwd)
    else {
        return json!({ "ok": false });
    };
    if unshareable(req, ctx) {
        return bypass(ctx);
    }

    let key = entry_cache_key(k2);
    let Some((stored, meta, from_remote)) =
        lookup_or_claim(ctx, &key, local_test_key(k2), claim, "__meta__", |bytes| {
            serde_json::from_slice::<Value>(bytes).ok()
        })
    else {
        ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
        return json!({ "ok": false });
    };

    let dep_info_file = meta
        .get("dep_info_file")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let files: Vec<String> = meta
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if files.is_empty() {
        ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
        return json!({ "ok": false });
    }

    let Some(dir) = output_directory(&ctx.host_cwd, &host_out_dir, true) else {
        return json!({ "ok": false });
    };

    // Materialize every cached output artifact directly from CAS into `<host_out_dir>`.
    for fname in &files {
        if !is_safe_basename(fname) {
            return json!({ "ok": false });
        }
        let Some(blob_digest) = stored.outputs.get(&format!("file:{fname}")) else {
            ctx.stats.misses.fetch_add(1, Ordering::Relaxed);
            return json!({ "ok": false });
        };
        let dest = host_out_dir.join(fname);
        if fname == dep_info_file {
            // Rewrite canonical placeholders in `.d` back to the caller's live paths.
            let Ok(Some(raw)) = ctx.store.cas().get(blob_digest) else {
                return json!({ "ok": false });
            };
            let text = String::from_utf8_lossy(&raw)
                .replace(PLACEHOLDER_OUT_DIR, guest_out_dir)
                .replace(PLACEHOLDER_CWD, guest_cwd);
            if dir
                .replace(fname.as_ref())
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .is_err()
            {
                return json!({ "ok": false });
            }
        } else {
            // A test view shares private, verified files across test phases.
            // Writable files in the sandbox are always clones or copies.
            let is_exec = meta
                .get("executables")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(fname.as_str())));
            if let Some(files) = &ctx.artifacts {
                if req
                    .get("shared")
                    .and_then(|s| s.get(fname))
                    .filter(|s| s[1].as_u64() == Some(if is_exec { 0o755 } else { 0o644 }))
                    .and_then(|s| s[0].as_str())
                    .is_some_and(|guest| files.repeat(&dest, *blob_digest, is_exec, guest))
                {
                    continue;
                }
                if let Some(bytes) = files.share(ctx.store.cas(), &dest, *blob_digest, is_exec) {
                    ctx.stats.shared_bytes.fetch_add(bytes, Ordering::Relaxed);
                    continue;
                }
                if let Some(bytes) = files.restore(&dest, *blob_digest, is_exec) {
                    ctx.stats.reused_bytes.fetch_add(bytes, Ordering::Relaxed);
                    files.remember(&dest, *blob_digest);
                    continue;
                }
            }
            match ctx
                .store
                .cas()
                .clone_writable_into(blob_digest, &dest, is_exec)
            {
                Ok(LinkKind::Cloned) => {
                    ctx.stats.cow_clones.fetch_add(1, Ordering::Relaxed);
                }
                Ok(LinkKind::Copied) => {
                    if let Some(files) = &ctx.artifacts {
                        files.remember(&dest, *blob_digest);
                    }
                    if let Ok(meta) = dest.symlink_metadata() {
                        ctx.stats
                            .copied_bytes
                            .fetch_add(meta.len(), Ordering::Relaxed);
                    }
                }
                Ok(LinkKind::Hardlinked) => unreachable!("writable outputs cannot alias CAS blobs"),
                Err(_) => return json!({ "ok": false }),
            }
        }
    }

    // Keep hot crate entries fresh for shared-store LRU GC.
    ctx.store.actions().touch_if_older(&key, LRU_TOUCH_INTERVAL);

    let stdout = meta
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace(PLACEHOLDER_OUT_DIR, guest_out_dir)
        .replace(PLACEHOLDER_CWD, guest_cwd);
    let stderr = meta
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace(PLACEHOLDER_OUT_DIR, guest_out_dir)
        .replace(PLACEHOLDER_CWD, guest_cwd);

    ctx.stats.hits.fetch_add(1, Ordering::Relaxed);
    if k2.starts_with("vendor-test:") {
        ctx.stats.vendor_test_hits.fetch_add(1, Ordering::Relaxed);
    } else if k2.starts_with("workspace-test:") {
        ctx.stats
            .workspace_test_hits
            .fetch_add(1, Ordering::Relaxed);
    }
    if from_remote {
        ctx.stats.remote_hits.fetch_add(1, Ordering::Relaxed);
    }

    json!({
        "ok": true,
        "stdout": stdout,
        "stderr": stderr,
    })
}

fn string_list(req: &Value, field: &str) -> Vec<String> {
    req.get(field)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn handle_store(req: &Value, ctx: &ServerCtx) -> Value {
    let Some(k1) = req.get("k1").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let Some(k2) = req.get("k2").and_then(Value::as_str) else {
        return json!({ "ok": false });
    };
    let files = string_list(req, "files");
    let dep_paths = string_list(req, "dep_paths");
    if files.is_empty() || dep_paths.is_empty() {
        return json!({ "ok": false });
    }

    // Selected-test units and declared-input macro results stay local.
    // Keep ordinary crate entries eligible for remote reuse.
    let mut provenance = ctx.entry_provenance.clone();
    let local_only = local_test_key(k1) || local_test_key(k2);
    if local_only {
        provenance.tier = CacheTier::Local;
    }
    // A bound K2 cannot recur, but its K1 manifest still lets the next run
    // learn that without waiting on this unit's producer claim.
    let entry = if unshareable(req, ctx) {
        None
    } else {
        let Some(entry) = store_entry(req, ctx, k2, &files, &provenance) else {
            return json!({ "ok": false });
        };
        Some(entry)
    };

    // Store K1 → dep_paths manifest so future runs (including cold CI runners) can compute K2.
    // On warm fanout edits, K1's dep_paths are usually identical to the prior
    // compilation; skip redundant CAS + ActionCache writes when already present
    // and verified locally.
    let Ok(manifest_bytes) = serde_json::to_vec(&dep_paths) else {
        return json!({ "ok": false });
    };
    let manifest_key = manifest_cache_key(k1);
    let expected_manifest_digest = Digest::of(&manifest_bytes);
    let manifest_already_stored = ctx
        .store
        .actions()
        .lookup(&manifest_key)
        .ok()
        .flatten()
        .is_some_and(|existing| {
            existing.outputs.get("manifest") == Some(&expected_manifest_digest)
                && provenance_ok(&existing, ctx.require_enforced)
                && ctx
                    .store
                    .cas()
                    .has_verified(&expected_manifest_digest)
                    .unwrap_or(false)
        });
    let (manifest_stored, manifest_result) = if manifest_already_stored {
        (
            true,
            StoredResult {
                exit_code: 0,
                test_exit_code: None,
                outputs: BTreeMap::from([("manifest".to_owned(), expected_manifest_digest)]),
                provenance: Some(provenance),
            },
        )
    } else {
        let Ok(manifest_digest) = ctx.store.cas().put(&manifest_bytes) else {
            return json!({ "ok": false });
        };
        let result = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("manifest".to_owned(), manifest_digest)]),
            provenance: Some(provenance),
        };
        let stored = ctx.guard.actions().insert(&manifest_key, &result).is_ok();
        (stored, result)
    };

    // Best-effort upload to remote cache (entry first, then manifest) if Promotable.
    if let Some(remote) = ctx.remote.as_ref().filter(|_| !local_only) {
        if let Some((entry_key, entry_result)) = &entry {
            let _ = remote.upload_stored_result(entry_key, entry_result, ctx.store.cas());
        }
        if manifest_stored {
            let _ = remote.upload_stored_result(&manifest_key, &manifest_result, ctx.store.cas());
        }
    }

    if entry.is_some() {
        ctx.stats.stores.fetch_add(1, Ordering::Relaxed);
    }
    json!({ "ok": true })
}

/// Copy one compilation's outputs into the CAS and publish its K2 entry.
fn store_entry(
    req: &Value,
    ctx: &ServerCtx,
    k2: &str,
    files: &[String],
    provenance: &Provenance,
) -> Option<(Digest, StoredResult)> {
    let guest_out_dir = req.get("out_dir").and_then(Value::as_str)?;
    let guest_cwd = req.get("cwd").and_then(Value::as_str)?;
    let dep_info_file = req.get("dep_info_file").and_then(Value::as_str)?;
    let host_out_dir = translate_sandbox_path(guest_out_dir, &ctx.guest_cwd, &ctx.host_cwd)?;
    let dir = output_directory(&ctx.host_cwd, &host_out_dir, false)?;
    let mut outputs: BTreeMap<String, Digest> = BTreeMap::new();
    let mut executables: Vec<String> = Vec::new();

    for fname in files {
        if !is_safe_basename(fname) {
            return None;
        }
        let full = host_out_dir.join(fname);
        let meta = fs::symlink_metadata(&full).ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 != 0 {
                executables.push(fname.clone());
            }
        }
        let digest = if fname == dep_info_file {
            let raw = dir
                .read(fname.as_ref())
                .and_then(std::io::read_to_string)
                .ok()?;
            let norm = raw
                .replace(guest_out_dir, PLACEHOLDER_OUT_DIR)
                .replace(guest_cwd, PLACEHOLDER_CWD);
            ctx.store.cas().put(norm.as_bytes()).ok()?
        } else {
            let (d, kind) = ctx.store.cas().put_file_cow(&full).ok()?;
            if let Some(files) = &ctx.artifacts {
                files.remember(&full, d);
            }
            if kind == LinkKind::Cloned {
                ctx.stats.cow_clones.fetch_add(1, Ordering::Relaxed);
            }
            d
        };
        outputs.insert(format!("file:{fname}"), digest);
    }

    let meta_doc = json!({
        "files": files,
        "executables": executables,
        "dep_info_file": dep_info_file,
        "stdout": req.get("stdout").and_then(Value::as_str).unwrap_or_default(),
        "stderr": req.get("stderr").and_then(Value::as_str).unwrap_or_default(),
    });
    let meta_bytes = serde_json::to_vec(&meta_doc).ok()?;
    let meta_digest = ctx.store.cas().put(&meta_bytes).ok()?;
    outputs.insert("__meta__".to_owned(), meta_digest);

    let entry_result = StoredResult {
        exit_code: 0,
        test_exit_code: None,
        outputs,
        provenance: Some(provenance.clone()),
    };
    let entry_key = entry_cache_key(k2);
    ctx.guard.actions().insert(&entry_key, &entry_result).ok()?;
    Some((entry_key, entry_result))
}

fn provenance_ok(stored: &StoredResult, require_enforced: bool) -> bool {
    if !require_enforced {
        return true;
    }
    stored
        .provenance
        .as_ref()
        .is_some_and(|p| p.grade >= EnforcementGrade::Enforced)
}

fn output_directory(root: &Path, path: &Path, create: bool) -> Option<Directory> {
    Directory::beneath(root, path.strip_prefix(root).ok()?, create).ok()
}

fn is_safe_basename(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// Translate a sandbox-internal path (`guest_path`) to its real host path under
/// `host_cwd`, enforcing strict containment so a sandboxed child can never read
/// or write outside its own sandbox directory.
fn translate_sandbox_path(guest_path: &str, guest_cwd: &Path, host_cwd: &Path) -> Option<PathBuf> {
    let p = Path::new(guest_path);
    let rel = if let Ok(r) = p.strip_prefix(guest_cwd) {
        r.to_path_buf()
    } else if let Ok(c) = fs::canonicalize(p) {
        c.strip_prefix(guest_cwd).ok()?.to_path_buf()
    } else {
        return None;
    };
    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            _ => return None,
        }
    }
    Some(host_cwd.join(rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad8(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes.resize(bytes.len().div_ceil(8) * 8, 0);
        bytes
    }

    /// A thin Mach-O with the given `LC_RPATH`s and `LC_LOAD_DYLIB`s.
    fn macho(rpaths: &[&str], dylibs: &[&str]) -> Vec<u8> {
        let mut commands = Vec::new();
        for rpath in rpaths {
            let text = pad8([rpath.as_bytes(), &[0]].concat());
            let len = 12 + text.len() as u32;
            let len = len.div_ceil(8) * 8;
            let mut command = [
                0x8000_001c_u32.to_le_bytes(),
                len.to_le_bytes(),
                12u32.to_le_bytes(),
            ]
            .concat();
            command.extend(text);
            command.resize(len as usize, 0);
            commands.push(command);
        }
        for dylib in dylibs {
            let text = [dylib.as_bytes(), &[0]].concat();
            let len = (24 + text.len() as u32).div_ceil(8) * 8;
            let mut command = [0xc_u32, len, 24, 2, 0x10000, 0x10000]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<u8>>();
            command.extend(text);
            command.resize(len as usize, 0);
            commands.push(command);
        }
        let body: Vec<u8> = commands.concat();
        let mut out = [
            0xfeed_facf_u32,
            0x0100_000c,
            0,
            6,
            commands.len() as u32,
            body.len() as u32,
            0,
            0,
        ]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect::<Vec<u8>>();
        out.extend(body);
        out
    }

    /// A minimal ELF64 with one `PT_LOAD` covering the file, an optional
    /// `PT_INTERP`, and a dynamic section with `DT_NEEDED`/`DT_RUNPATH`.
    fn elf(interpreter: Option<&str>, needed: &[&str], runpath: Option<&str>) -> Vec<u8> {
        let phnum = 2 + interpreter.is_some() as usize;
        let phoff = 64usize;
        let after_ph = phoff + phnum * 56;
        let mut strtab = vec![0u8];
        let mut string = |text: &str| {
            let at = strtab.len() as u64;
            strtab.extend(text.as_bytes());
            strtab.push(0);
            at
        };
        let mut dynamic: Vec<(u64, u64)> = needed.iter().map(|n| (1, string(n))).collect();
        if let Some(runpath) = runpath {
            dynamic.push((29, string(runpath)));
        }
        let interp_at = after_ph;
        let interp = interpreter
            .map(|i| [i.as_bytes(), &[0]].concat())
            .unwrap_or_default();
        let strtab_at = interp_at + interp.len();
        let dynamic_at = (strtab_at + strtab.len()).div_ceil(8) * 8;
        dynamic.push((5, strtab_at as u64));
        dynamic.push((0, 0));
        let total = dynamic_at + dynamic.len() * 16;
        let mut out = vec![0u8; total];
        out[..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
        out[54..56].copy_from_slice(&56u16.to_le_bytes());
        out[56..58].copy_from_slice(&(phnum as u16).to_le_bytes());
        let mut header = |index: usize, kind: u32, offset: usize, size: usize| {
            let at = phoff + index * 56;
            out[at..at + 4].copy_from_slice(&kind.to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&(offset as u64).to_le_bytes());
            out[at + 16..at + 24].copy_from_slice(&(offset as u64).to_le_bytes());
            out[at + 32..at + 40].copy_from_slice(&(size as u64).to_le_bytes());
        };
        header(0, 1, 0, total);
        header(1, 2, dynamic_at, dynamic.len() * 16);
        if interpreter.is_some() {
            header(2, 3, interp_at, interp.len());
        }
        out[interp_at..interp_at + interp.len()].copy_from_slice(&interp);
        out[strtab_at..strtab_at + strtab.len()].copy_from_slice(&strtab);
        for (i, (tag, value)) in dynamic.iter().enumerate() {
            let at = dynamic_at + i * 16;
            out[at..at + 8].copy_from_slice(&tag.to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&value.to_le_bytes());
        }
        out
    }

    #[test]
    fn wrapper_closure_follows_a_private_elf_loader_and_runpath() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let glibc = root.join("store/glibc/lib");
        let private = root.join("bin/lib");
        fs::create_dir_all(&glibc).unwrap();
        fs::create_dir_all(&private).unwrap();
        let loader = glibc.join("ld-linux.so.2");
        fs::write(&loader, elf(None, &[], None)).unwrap();
        // libc resolves through the loader's own directory, as in Nix.
        fs::write(glibc.join("libc.so.6"), elf(None, &[], None)).unwrap();
        fs::write(
            private.join("libgcc_s.so.1"),
            elf(None, &["libc.so.6"], None),
        )
        .unwrap();
        let wrapper = root.join("bin/wrapper");
        fs::write(
            &wrapper,
            elf(
                Some(loader.to_str().unwrap()),
                &["libgcc_s.so.1", "libc.so.6", "libmissing.so"],
                Some("$ORIGIN/lib"),
            ),
        )
        .unwrap();
        assert_eq!(
            loader::closure(&wrapper),
            vec![
                private.join("libgcc_s.so.1"),
                glibc.join("ld-linux.so.2"),
                glibc.join("libc.so.6"),
            ]
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn wrapper_closure_resolves_macho_rpaths_and_skips_system_dylibs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let store = root.join("store/libiconv/lib");
        fs::create_dir_all(&store).unwrap();
        fs::create_dir_all(root.join("bin/lib")).unwrap();
        let iconv = store.join("libiconv.2.dylib");
        fs::write(&iconv, macho(&[], &["/usr/lib/libSystem.B.dylib"])).unwrap();
        let private = root.join("bin/lib/libprivate.dylib");
        fs::write(&private, macho(&[], &[iconv.to_str().unwrap()])).unwrap();
        let wrapper = root.join("bin/wrapper");
        fs::write(
            &wrapper,
            macho(
                &["@loader_path/lib"],
                &[
                    "@rpath/libprivate.dylib",
                    "/usr/lib/libSystem.B.dylib",
                    "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
                ],
            ),
        )
        .unwrap();
        assert_eq!(loader::closure(&wrapper), vec![private, iconv]);
        // Text files and missing files contribute nothing.
        fs::write(root.join("script"), b"#!/bin/sh\n").unwrap();
        assert!(loader::closure(&root.join("script")).is_empty());
        assert!(loader::closure(&root.join("absent")).is_empty());
    }

    #[test]
    fn wrapper_closure_of_this_binary_is_outside_system_roots() {
        // The test binary links like the wrapper: inside `nix develop` it
        // carries the same `/nix/store` dependencies.
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        let closure = wrapper_runtime_closure(&exe);
        for path in closure.iter() {
            assert!(path.is_file(), "{}", path.display());
            assert!(!loader::is_system(path), "{}", path.display());
        }
        if cfg!(target_os = "macos") && std::env::var_os("IN_NIX_SHELL").is_some() {
            assert!(
                closure.iter().any(|p| p.starts_with("/nix/store")),
                "{closure:?}"
            );
        }
        assert!(Arc::ptr_eq(&closure, &wrapper_runtime_closure(&exe)));
    }

    #[test]
    fn sharing_is_confined_to_private_cargo_libraries() {
        let guest = Path::new("/work");
        let lib = "liba-0123456789abcdef.rlib";
        let selected = library_relative(&format!("/work/target/debug/deps/{lib}"), guest).unwrap();
        assert!(library_relative(
            "/work/target/release/build/pkg/0123456789abcdef/out/liba-0123456789abcdef.rmeta",
            guest
        )
        .is_some());
        for bad in [
            format!("/work/target/debug/../{lib}"),
            format!("/tmp/target/debug/deps/{lib}"),
            format!("/work/target/debug/build/pkg/123456789abcdef0/out/{lib}"),
            format!("/work/src/{lib}"),
            format!("/work/target/debug/deps/{lib}.so"),
            "/work/target/debug/deps/liba.rlib".to_owned(),
        ] {
            assert!(library_relative(&bad, guest).is_none(), "{bad}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let cas = anneal_cas::Cas::open(root.join("store")).unwrap();
        let outside = root.join("outside");
        fs::create_dir_all(outside.join("debug/deps")).unwrap();
        fs::write(outside.join("debug/deps").join(lib), vec![42; 8192]).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("target")).unwrap();
        assert_eq!(share_outputs(&cas, &root, &BTreeSet::from([selected])), 0);
        assert!(cas.list_blobs().unwrap().is_empty());
    }

    fn test_server(tmp: &tempfile::TempDir) -> ServerCtx {
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        ServerCtx {
            allow_cache: true,
            transient_root: false,
            machine_jobs: None,
            permit_failed: Default::default(),
            shutdown: Default::default(),
            candidates: None,
            artifacts: None,
            host_cwd: tmp.path().to_owned(),
            guest_cwd: "/work".into(),
            guard: store.lock().unwrap(),
            store,
            remote: None,
            require_enforced: false,
            entry_provenance: Provenance {
                platform: trust::host_platform(),
                grade: EnforcementGrade::Enforced,
                tier: CacheTier::Promotable,
                warm_state: false,
            },
            stats: Default::default(),
        }
    }

    #[test]
    fn syntactically_valid_manifest_tampering_still_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_server(&tmp);
        let key = manifest_cache_key("workspace-test:manifest");
        let digest = ctx.store.cas().put(br#"["a.rs"]"#).unwrap();
        let stored = StoredResult {
            outputs: BTreeMap::from([("manifest".to_owned(), digest)]),
            exit_code: 0,
            test_exit_code: None,
            provenance: Some(ctx.entry_provenance.clone()),
        };
        ctx.guard.actions().insert(&key, &stored).unwrap();
        let req = json!({"k1": "workspace-test:manifest"});
        assert_eq!(handle_manifest(&req, &ctx, &mut None)["ok"], true);
        let hex = digest.to_hex();
        let blob = ctx
            .store
            .store_root()
            .join("objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        fs::write(blob, br#"["b.rs"]"#).unwrap();
        assert_eq!(handle_manifest(&req, &ctx, &mut None)["ok"], false);
    }

    #[test]
    fn selected_test_units_are_local_even_on_enforced_hosts() {
        for namespace in ["vendor-test", "workspace-test"] {
            let k1 = format!("{namespace}:x");
            let k2 = format!("{namespace}:y");
            let tmp = tempfile::tempdir().unwrap();
            let ctx = test_server(&tmp);
            fs::create_dir(tmp.path().join("target")).unwrap();
            fs::write(tmp.path().join("target/lib.rlib"), b"object").unwrap();
            let req = json!({"k1":k1,"k2":k2,"cwd":"/work","out_dir":"/work/target",
            "dep_info_file":"lib.d","files":["lib.rlib"],"dep_paths":["lib.rs"]});
            assert_eq!(handle_store(&req, &ctx)["ok"], true);
            for key in [manifest_cache_key(&k1), entry_cache_key(&k2)] {
                let stored = ctx
                    .store
                    .actions()
                    .lookup_verified(&key, ctx.store.cas(), anneal_store::Verify::Hash)
                    .unwrap()
                    .unwrap();
                assert_eq!(stored.provenance.unwrap().tier, CacheTier::Local);
            }
            fs::remove_file(tmp.path().join("target/lib.rlib")).unwrap();
            assert_eq!(handle_fetch(&req, &ctx, &mut None)["ok"], true);
            assert_eq!(
                ctx.stats.snapshot().workspace_test_hits,
                u64::from(namespace == "workspace-test")
            );
            assert_eq!(
                ctx.stats.snapshot().vendor_test_hits,
                u64::from(namespace == "vendor-test")
            );
        }
    }

    #[test]
    fn bound_keys_in_a_transient_root_skip_claims_and_entries_but_keep_manifests() {
        let k1 = "bound-k1";
        let req = |bound: bool| {
            json!({"k1":k1,"k2":"bound-k2","bound":bound,"cwd":"/work","out_dir":"/work/target",
                "dep_info_file":"lib.d","files":["lib.rlib"],"dep_paths":["env:OUT_DIR"]})
        };
        for transient in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let mut ctx = test_server(&tmp);
            ctx.transient_root = transient;
            fs::create_dir(tmp.path().join("target")).unwrap();
            fs::write(tmp.path().join("target/lib.rlib"), b"object").unwrap();

            // Bound lookups neither wait for nor take a producer claim.
            let mut claim = None;
            let manifest = handle_manifest(&req(true), &ctx, &mut claim);
            assert_eq!(manifest["bypass"] == true, transient, "{manifest}");
            assert_eq!(claim.is_none(), transient);
            drop(claim);
            let mut claim = None;
            let fetch = handle_fetch(&req(true), &ctx, &mut claim);
            assert_eq!(fetch["bypass"] == true, transient, "{fetch}");
            assert_eq!(claim.is_none(), transient);
            drop(claim);
            assert_eq!(ctx.stats.snapshot().misses, 2);

            assert_eq!(handle_store(&req(true), &ctx)["ok"], true);
            let entry = ctx
                .store
                .actions()
                .lookup(&entry_cache_key("bound-k2"))
                .unwrap();
            assert_eq!(entry.is_some(), !transient);
            assert_eq!(ctx.stats.snapshot().stores, u64::from(!transient));
            let blobs = ctx.store.cas().list_blobs().unwrap().len();
            // Manifest only, or manifest, metadata and the library.
            assert_eq!(blobs, if transient { 1 } else { 3 });
            // The manifest still lets the next run decline without a claim.
            let manifest = handle_manifest(&req(false), &ctx, &mut None);
            assert_eq!(manifest["dep_paths"], json!(["env:OUT_DIR"]));

            // An unbound key is stored even in a transient root.
            assert_eq!(handle_store(&req(false), &ctx)["ok"], true);
            assert!(ctx
                .store
                .actions()
                .lookup(&entry_cache_key("bound-k2"))
                .unwrap()
                .is_some());
        }
    }

    #[test]
    fn disconnect_without_publication_releases_manifest_and_entry_claims() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_server(&tmp);
        for (req, key) in [
            (json!({"op":"manifest","k1":"x"}), manifest_cache_key("x")),
            (
                json!({"op":"fetch","k2":"y","cwd":"/work","out_dir":"/work/target"}),
                entry_cache_key("y"),
            ),
        ] {
            thread::scope(|scope| {
                let (mut client, server) = UnixStream::pair().unwrap();
                let worker = scope.spawn(|| handle_connection(server, &ctx));
                writeln!(client, "{req}").unwrap();
                let mut response = String::new();
                BufReader::new(&client).read_line(&mut response).unwrap();
                assert_eq!(
                    serde_json::from_str::<Value>(&response).unwrap(),
                    json!({"ok":false})
                );
                assert!(matches!(
                    ctx.guard.claim_producer(&key, Duration::ZERO),
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut
                ));
                // A failed rustc exits without issuing a Store RPC.
                drop(client);
                worker.join().unwrap().unwrap();
                ctx.guard.claim_producer(&key, Duration::ZERO).unwrap();
            });
        }
    }

    #[test]
    fn warm_macro_context_shares_commands_but_tracks_inputs_and_state() {
        let make = |command: &str, source: &str, tag: &str, state: &str| {
            let builder = Action::builder(command, ["./cargo", command])
                .env("ANNEAL_CARGO_BUILD_EPOCH", "3")
                .env("TAG", tag)
                .source_input("source", "src/main.rs", Digest::of(source.as_bytes()))
                .state_read(Digest::of(state.as_bytes()), vec!["vendor".into()])
                .state_mutate(Digest::of(b"owner"), vec!["target".into()]);
            if command == "test" {
                builder.test_action().build()
            } else {
                builder.output("app", "target/app").build()
            }
        };
        let context = |action: &Action| macro_context(action, Path::new("/work"), |_| true);
        let base = make("build", "code", "one", "v1");
        let tests = make("test", "code", "one", "v1");
        assert_ne!(
            anneal_action::action_digest(&base),
            anneal_action::action_digest(&tests)
        );
        assert_eq!(context(&base), context(&tests));
        assert_ne!(context(&base), context(&make("build", "edit", "one", "v1")));
        assert_ne!(context(&base), context(&make("build", "code", "two", "v1")));
        assert_ne!(context(&base), context(&make("build", "code", "one", "v2")));
        assert_ne!(
            context(&base),
            macro_context(&base, Path::new("/other"), |_| true)
        );
        assert_eq!(vendor_macro_context(&base, Path::new("/work")), None);
    }

    #[test]
    fn restricted_vendor_macro_context_retains_declared_and_cargo_inputs() {
        let context = |path: &str, contents: &[u8]| {
            let action = Action::builder("build", ["./cargo", "build"])
                .env("ANNEAL_CARGO_BUILD_EPOCH", "3")
                .env("ANNEAL_VENDOR_MACRO_INPUTS", r#"["schema.txt"]"#)
                .source_input(path, path, Digest::of(contents))
                .state_mutate(Digest::of(b"owner"), vec!["target".into()])
                .build();
            vendor_macro_context(&action, Path::new("/work")).unwrap()
        };
        for path in [
            "schema.txt",
            "vendor/dep/src/lib.rs",
            ".cargo/config.toml",
            "member/Cargo.toml",
            "Cargo.lock",
            "build.rs",
            "BUILD",
            "BUILD.anneal",
        ] {
            assert_ne!(context(path, b"old"), context(path, b"new"), "{path}");
        }
        assert_eq!(context("notes.md", b"old"), context("notes.md", b"new"));
    }

    #[test]
    fn translate_sandbox_path_enforces_containment() {
        let guest = Path::new("/work");
        let host = Path::new("/tmp/sbx-1/work");
        assert_eq!(
            translate_sandbox_path("/work/target/debug/deps", guest, host),
            Some(PathBuf::from("/tmp/sbx-1/work/target/debug/deps"))
        );
        assert_eq!(translate_sandbox_path("/etc/passwd", guest, host), None);
        assert_eq!(
            translate_sandbox_path("/work/target/../../etc", guest, host),
            None
        );
    }

    #[test]
    fn basename_validator_rejects_traversal() {
        assert!(is_safe_basename("libserde-1234.rlib"));
        assert!(!is_safe_basename("../evil"));
        assert!(!is_safe_basename("sub/file"));
        assert!(!is_safe_basename(""));
    }

    #[test]
    fn shutdown_unblocks_waiting_manifest_claim_and_held_miss_claim_promptly() {
        use std::sync::Barrier;
        use std::time::Instant;

        // 1) Waiting peer unblocks promptly on shutdown instead of waiting out 60s.
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Arc::new(test_server(&tmp));
        let key = manifest_cache_key("shutdown-wait");
        let _held = ctx.guard.claim_producer(&key, Duration::ZERO).unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let waiter = {
            let ctx = Arc::clone(&ctx);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let mut claim = None;
                let resp = handle_manifest(&json!({"k1": "shutdown-wait"}), &ctx, &mut claim);
                (resp, claim.is_some(), Instant::now())
            })
        };
        barrier.wait();
        thread::sleep(Duration::from_millis(20));
        let shutdown_at = Instant::now();
        ctx.shutdown.store(true, Ordering::Release);
        let (resp, has_claim, finished_at) = waiter.join().unwrap();
        assert_eq!(resp["ok"], false);
        assert!(!has_claim);
        assert!(
            finished_at.saturating_duration_since(shutdown_at) < Duration::from_millis(250),
            "manifest waiter did not wake promptly on shutdown"
        );

        // 2) Held miss claim on an open socket releases promptly on shutdown.
        let tmp2 = tempfile::tempdir().unwrap();
        let ctx2 = Arc::new(test_server(&tmp2));
        let key2 = manifest_cache_key("shutdown-hold");
        let (mut client, server) = UnixStream::pair().unwrap();
        let worker = {
            let ctx2 = Arc::clone(&ctx2);
            thread::spawn(move || handle_connection(server, &ctx2))
        };
        writeln!(
            client,
            "{}",
            json!({"op": "manifest", "k1": "shutdown-hold"})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ok"], false);
        assert!(ctx2.guard.is_producer_claimed(&key2));

        let shutdown_at = Instant::now();
        ctx2.shutdown.store(true, Ordering::Release);
        worker.join().unwrap().unwrap();
        assert!(
            shutdown_at.elapsed() < Duration::from_secs(1),
            "held miss claim did not release promptly on shutdown"
        );
        assert!(!ctx2.guard.is_producer_claimed(&key2));
        drop(client);
    }

    #[test]
    fn enforced_manifest_waiter_waits_for_enforced_publication() {
        use std::sync::Barrier;
        use std::time::Instant;

        let tmp = tempfile::tempdir().unwrap();
        let mut server = test_server(&tmp);
        server.require_enforced = true;
        let ctx = Arc::new(server);
        let key = manifest_cache_key("enforced-only");
        let held = ctx.guard.claim_producer(&key, Duration::ZERO).unwrap();

        let barrier = Arc::new(Barrier::new(2));
        let waiter = {
            let ctx = Arc::clone(&ctx);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                let mut claim = None;
                let resp = handle_manifest(&json!({"k1": "enforced-only"}), &ctx, &mut claim);
                (resp, Instant::now())
            })
        };
        barrier.wait();
        thread::sleep(Duration::from_millis(25));

        // Publish a BestEffort entry first: enforced waiter must stay parked.
        let manifest_digest = ctx.store.cas().put(br#"["src/lib.rs"]"#).unwrap();
        let weak = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("manifest".to_owned(), manifest_digest)]),
            provenance: Some(Provenance {
                platform: trust::host_platform(),
                grade: EnforcementGrade::Unenforced,
                tier: CacheTier::Local,
                warm_state: false,
            }),
        };
        ctx.guard.actions().insert(&key, &weak).unwrap();
        thread::sleep(Duration::from_millis(35));
        assert!(
            !waiter.is_finished(),
            "enforced waiter must not wake on BestEffort publication"
        );

        // Now publish an Enforced entry: waiter must wake in parallel while claim is still held.
        let strong = StoredResult {
            exit_code: 0,
            test_exit_code: None,
            outputs: BTreeMap::from([("manifest".to_owned(), manifest_digest)]),
            provenance: Some(Provenance {
                platform: trust::host_platform(),
                grade: EnforcementGrade::Enforced,
                tier: CacheTier::Promotable,
                warm_state: false,
            }),
        };
        let published_at = Instant::now();
        ctx.guard.actions().insert(&key, &strong).unwrap();
        let (resp, woke_at) = waiter.join().unwrap();
        drop(held);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["dep_paths"], json!(["src/lib.rs"]));
        assert!(
            woke_at.saturating_duration_since(published_at) < Duration::from_millis(250),
            "enforced waiter wake took too long"
        );
    }
}
