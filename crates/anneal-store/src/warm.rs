//! The warm-tree commit record (`docs/proposals/anneal-store.md` §3.2).
//!
//! A [`WarmManifest`] is one small file under `local/warm-meta/<key>/inputs`
//! whose **presence is a transaction commit** and whose **contents are the
//! reuse baseline**. It records, for every declared input of the warm working
//! tree: the content digest anneal placed, and the `(mtime, ctime, size)` the file
//! carried when staged. It lives *beside* the warm tree, never inside it — the
//! record vouches for the tree, so it must be unreachable from the process
//! running inside the tree.
//!
//! Two roles, one file:
//!
//! - **Commit record** — the executor's warm transaction does
//!   BEGIN (delete the manifest) → sync and record inputs → run the tool → COMMIT (write
//!   the manifest atomically, on success only). Absence means "unproven", and
//!   the next run cold-populates rather than trusting a half-synced tree.
//! - **Drift baseline** — on reuse, an input whose digest is unchanged is
//!   still stat-checked against the recorded `(mtime, ctime, size)`; a mismatch means
//!   something touched the file since staging (power loss tearing a just-
//!   placed input, an external edit, a `LoudBestEffort` escape), and it is
//!   re-placed — with a fresh mtime, so the native tool rebuilds exactly what
//!   depended on it. The check self-heals in the safe direction.
//!
//! The `owner` line is informational (for `doctor` and puzzled humans); owner
//! identity is enforced by the state key itself, not by this file.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use anneal_core::{Digest, DigestHasher};

use crate::Recovered;

const MANIFEST_HEADER: &str = "anneal-warm v4";
// Older readers must cold-populate instead of silently ignoring staged links.
const TREE_HEADER: &str = "anneal-warm v4 ";

/// One declared input as staged: content digest + the stat facts
/// drift-checking needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WarmEntry {
    pub digest: Digest,
    /// mtime in nanoseconds since the epoch, as stat'd at staging.
    pub mtime_nanos: u128,
    /// A script can restore mtime after changing bytes. Unix status change
    /// time also moves on those writes and cannot be set via utimensat.
    pub ctime_nanos: i128,
    pub size: u64,
}

fn change_time(meta: &fs::Metadata) -> i128 {
    use std::os::unix::fs::MetadataExt;
    i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
}

impl WarmEntry {
    /// Whether the file at `path` still matches this entry's recorded stat.
    /// Any mismatch — including an unreadable or missing file — is `false`:
    /// the caller then re-places the input, which is always safe (never
    /// unsound) because a re-placed file gets a fresh mtime.
    pub fn matches_file(&self, path: &Path) -> bool {
        self.matches_input(path, None)
    }

    /// Check the expected executable bit when reusing an action input. A
    /// symlink to an otherwise matching file never satisfies a file input.
    pub fn matches_input(&self, path: &Path, executable: Option<bool>) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.is_file()
            || executable.is_some_and(|want| want != (meta.permissions().mode() & 0o111 != 0))
        {
            return false;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());
        mtime == Some(self.mtime_nanos)
            && meta.len() == self.size
            && change_time(&meta) == self.ctime_nanos
    }
}

/// The committed baseline of one warm working tree: the owner (informational)
/// and the declared-input entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmManifest {
    tree_layout: Option<Digest>,
    owner: String,
    entries: BTreeMap<PathBuf, WarmEntry>,
}

fn worker_count(items: usize, min_per_worker: usize) -> usize {
    let cpus = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8);
    let by_items = items / min_per_worker.max(1);
    cpus.min(by_items).max(1)
}

fn push_stat_fields(m: &fs::Metadata, depth: usize, out: &mut impl FnMut(&[u8])) {
    use std::os::unix::fs::MetadataExt;
    for field in [
        m.dev(),
        m.ino(),
        m.mode() as u64,
        m.size(),
        m.mtime() as u64,
        m.mtime_nsec() as u64,
    ] {
        out(&field.to_le_bytes());
    }
    // Renaming the top-level directory changes only its own ctime.
    if depth != 0 {
        out(&m.ctime().to_le_bytes());
        out(&m.ctime_nsec().to_le_bytes());
    }
}

/// Sequential subtree inventory appended to a flat byte buffer so parallel
/// workers feed the exact same byte stream into the parent hasher.
fn inventory_buf(path: &Path, buf: &mut Vec<u8>, depth: usize) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path)?;
    if depth > 128 || !(m.is_dir() || (depth != 0 && m.is_file() && m.nlink() == 1)) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    push_stat_fields(&m, depth, &mut |b| buf.extend_from_slice(b));
    let mut bytes = if m.is_file() { m.len() } else { 0 };
    if m.is_dir() {
        let mut names = fs::read_dir(path)?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort_unstable();
        buf.extend_from_slice(&(names.len() as u64).to_le_bytes());
        for name in names {
            buf.extend_from_slice(name.as_encoded_bytes());
            buf.push(0);
            bytes = bytes.saturating_add(inventory_buf(&path.join(name), buf, depth + 1)?);
        }
    }
    Ok(bytes)
}

/// Check a private tree for drift. Reject links and unsupported entries.
fn inventory(
    path: &Path,
    hash: &mut DigestHasher,
    depth: usize,
    parallel: bool,
) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::symlink_metadata(path)?;
    if depth > 128 || !(m.is_dir() || (depth != 0 && m.is_file() && m.nlink() == 1)) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    push_stat_fields(&m, depth, &mut |b| hash.update(b));
    let mut bytes = if m.is_file() { m.len() } else { 0 };
    if m.is_dir() {
        let mut dir_count = 0usize;
        let mut names = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if parallel && depth < 3 && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                dir_count += 1;
            }
            names.push(entry.file_name());
        }
        names.sort_unstable();
        hash.update(&(names.len() as u64).to_le_bytes());
        let workers = if parallel && names.len() >= 16 {
            worker_count(names.len(), 8)
        } else if parallel && depth < 3 && dir_count >= 6 {
            worker_count(names.len(), 2)
        } else {
            1
        };
        if workers > 1 {
            let chunk_size = if names.len() < 16 {
                1
            } else {
                (names.len() / (workers * 4)).clamp(4, 32)
            };
            let chunks: Vec<&[std::ffi::OsString]> = names.chunks(chunk_size).collect();
            type InventoryChunk = io::Result<(Vec<u8>, u64)>;
            let slots: Vec<Mutex<Option<InventoryChunk>>> =
                (0..chunks.len()).map(|_| Mutex::new(None)).collect();
            let next = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| {
                        while !failed.load(Ordering::Relaxed) {
                            let idx = next.fetch_add(1, Ordering::Relaxed);
                            let Some(chunk) = chunks.get(idx) else {
                                break;
                            };
                            let mut buf = Vec::with_capacity(chunk.len() * 96);
                            let mut chunk_bytes = 0u64;
                            let mut err = None;
                            for name in *chunk {
                                if failed.load(Ordering::Relaxed) {
                                    break;
                                }
                                buf.extend_from_slice(name.as_encoded_bytes());
                                buf.push(0);
                                match inventory_buf(&path.join(name), &mut buf, depth + 1) {
                                    Ok(b) => chunk_bytes = chunk_bytes.saturating_add(b),
                                    Err(e) => {
                                        failed.store(true, Ordering::Relaxed);
                                        err = Some(e);
                                        break;
                                    }
                                }
                            }
                            let res = match err {
                                Some(e) => Err(e),
                                None => Ok((buf, chunk_bytes)),
                            };
                            *slots[idx].lock().unwrap() = Some(res);
                        }
                    });
                }
            });
            for slot in slots {
                let Some(res) = slot.into_inner().unwrap() else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                let (buf, chunk_bytes) = res?;
                hash.update(&buf);
                bytes = bytes.saturating_add(chunk_bytes);
            }
        } else {
            for name in names {
                hash.update(name.as_encoded_bytes());
                hash.update(&[0]);
                bytes = bytes.saturating_add(inventory(
                    &path.join(name),
                    hash,
                    depth + 1,
                    parallel && depth < 4,
                )?);
            }
        }
    }
    Ok(bytes)
}

impl WarmManifest {
    /// Bound the number of saved compilations to one per selected test binary.
    pub fn test_checkpoint_key(owner: &str) -> Digest {
        Digest::of(format!("anneal-test-compile-v1\0{owner}").as_bytes())
    }

    /// Include a private tree in an existing validity stamp.
    pub fn hash_tree(root: &Path, hash: &mut DigestHasher) -> io::Result<u64> {
        inventory(root, hash, 0, true)
    }

    /// Independent stamp and logical file bytes for safe local retention.
    pub fn private_inventory(root: &Path) -> io::Result<(Digest, u64)> {
        let mut hash = DigestHasher::new();
        let bytes = Self::hash_tree(root, &mut hash)?;
        Ok((hash.finalize(), bytes))
    }

    pub fn new(owner: impl Into<String>, entries: BTreeMap<PathBuf, WarmEntry>) -> Self {
        WarmManifest {
            tree_layout: None,
            owner: owner.into(),
            entries,
        }
    }

    /// The action (and through it, target) that committed this baseline.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Directory, executable and link metadata for staged tree inputs.
    pub fn tree_layout(&self) -> Option<Digest> {
        self.tree_layout
    }

    /// Commit tree metadata atomically with the regular-file baseline.
    pub fn with_tree_layout(mut self, layout: Option<Digest>) -> Self {
        self.tree_layout = layout;
        self
    }

    pub fn entry(&self, path: &Path) -> Option<&WarmEntry> {
        self.entries.get(path)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&PathBuf, &WarmEntry)> {
        self.entries.iter()
    }

    /// Record the manifest for a `desired` input set by stat'ing the tree at
    /// `cwd`. Record staged inputs before running a tool that could alter
    /// them and commit only after success. A file that cannot be
    /// stat'd records zeroed stat facts, which simply forces a re-place on the
    /// next reuse (the safe direction).
    pub fn record(
        owner: &str,
        cwd: &Path,
        desired: &BTreeMap<PathBuf, Digest>,
    ) -> io::Result<WarmManifest> {
        let stat_one = |rel: &Path, digest: Digest| -> WarmEntry {
            let (mtime_nanos, ctime_nanos, size) = match fs::symlink_metadata(cwd.join(rel)) {
                Ok(meta) => (
                    meta.modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_nanos())
                        .unwrap_or(0),
                    change_time(&meta),
                    meta.len(),
                ),
                Err(_) => (0, 0, 0),
            };
            WarmEntry {
                digest,
                mtime_nanos,
                ctime_nanos,
                size,
            }
        };
        let workers = if desired.len() >= 64 {
            worker_count(desired.len(), 32)
        } else {
            1
        };
        let entries = if workers > 1 {
            let items: Vec<(&PathBuf, Digest)> = desired.iter().map(|(p, d)| (p, *d)).collect();
            let chunk_size = items.len().div_ceil(workers);
            let mut results: Vec<Vec<(PathBuf, WarmEntry)>> = Vec::with_capacity(workers);
            std::thread::scope(|scope| {
                let handles: Vec<_> = items
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .map(|(rel, digest)| ((*rel).clone(), stat_one(rel, *digest)))
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                for h in handles {
                    results.push(h.join().unwrap());
                }
            });
            results.into_iter().flatten().collect()
        } else {
            desired
                .iter()
                .map(|(rel, digest)| (rel.clone(), stat_one(rel, *digest)))
                .collect()
        };
        Ok(WarmManifest {
            tree_layout: None,
            owner: owner.to_owned(),
            entries,
        })
    }

    /// Write the manifest atomically (temp + rename), so its presence implies
    /// a complete file — the property that lets it double as the commit record.
    pub(crate) fn save_atomic(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_file_name(format!(
            "{}.tmp.{}",
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("inputs"),
            std::process::id()
        ));
        fs::write(&tmp, self.serialize())?;
        match fs::rename(&tmp, path) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    fn serialize(&self) -> String {
        let mut out = String::with_capacity(64 + self.entries.len() * 128);
        match self.tree_layout {
            Some(layout) => {
                let _ = writeln!(out, "{TREE_HEADER}{}", layout.to_hex());
            }
            None => {
                out.push_str(MANIFEST_HEADER);
                out.push('\n');
            }
        }
        out.push_str("owner ");
        out.push_str(&self.owner);
        out.push('\n');
        for (path, entry) in &self.entries {
            let _ = writeln!(
                out,
                "{}\t{}\t{}\t{}\t{}",
                entry.digest.to_hex(),
                entry.mtime_nanos,
                entry.ctime_nanos,
                entry.size,
                path.to_string_lossy()
            );
        }
        out
    }
}

/// Load a warm manifest through the tolerant path (§3.2 of the proposal):
///
/// - absent or header-corrupt → [`Recovered::Absent`] — no clean baseline, the
///   caller cold-populates, never a partial sync;
/// - entries with unparseable lines → [`Recovered::Degraded`] with the good
///   prefix: a *dropped* entry simply looks "not in the baseline" next reuse,
///   so its file is re-placed — the failure direction that costs work, never
///   correctness.
pub(crate) fn load_warm_manifest(path: &Path) -> io::Result<Recovered<WarmManifest>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            // Absent or non-UTF-8 torn bytes are "unproven", not a fatal error:
            // degrade cleanly so the caller cold-populates.
            return Ok(Recovered::Absent);
        }
        Err(e) => return Err(e),
    };
    let mut lines = text.lines();
    let tree_layout = match lines.next() {
        Some(MANIFEST_HEADER) => None,
        Some(header) => {
            let Some(layout) = header
                .strip_prefix(TREE_HEADER)
                .and_then(|s| Digest::from_hex(s).ok())
            else {
                return Ok(Recovered::Absent);
            };
            Some(layout)
        }
        None => return Ok(Recovered::Absent),
    };
    let Some(owner) = lines.next().and_then(|l| l.strip_prefix("owner ")) else {
        return Ok(Recovered::Absent);
    };
    let owner = owner.trim_end_matches('\r').to_owned();

    let mut entries = BTreeMap::new();
    let mut dropped = 0usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.splitn(5, '\t');
        let (Some(hex), Some(mtime), Some(ctime), Some(size), Some(path)) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            dropped += 1;
            continue;
        };
        // Reconciliation removes entries absent from the new action. A
        // damaged manifest must never authorize removal outside the slot.
        if path.is_empty()
            || !Path::new(path)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Ok(Recovered::Absent);
        }
        match (
            Digest::from_hex(hex),
            mtime.parse::<u128>(),
            ctime.parse::<i128>(),
            size.parse::<u64>(),
        ) {
            (Ok(digest), Ok(mtime_nanos), Ok(ctime_nanos), Ok(size)) => {
                entries.insert(
                    PathBuf::from(path),
                    WarmEntry {
                        digest,
                        mtime_nanos,
                        ctime_nanos,
                        size,
                    },
                );
            }
            _ => dropped += 1,
        }
    }

    if dropped > 0 {
        Ok(Recovered::Degraded {
            value: WarmManifest {
                owner,
                entries,
                tree_layout,
            },
            note: format!("{dropped} unparseable warm-manifest line(s) dropped"),
        })
    } else {
        Ok(Recovered::Clean(WarmManifest {
            owner,
            entries,
            tree_layout,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desired(pairs: &[(&str, Digest)]) -> BTreeMap<PathBuf, Digest> {
        pairs.iter().map(|(p, d)| (PathBuf::from(p), *d)).collect()
    }

    #[test]
    fn staged_tree_layout_round_trips_and_bad_headers_force_cold_population() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inputs");
        let m = WarmManifest::new("owner", BTreeMap::new())
            .with_tree_layout(Some(Digest::of(b"links")));
        m.save_atomic(&path).unwrap();
        let Recovered::Clean(restored) = load_warm_manifest(&path).unwrap() else {
            panic!("missing warm layout");
        };
        assert_eq!(restored, m);
        fs::write(&path, "anneal-warm v3 broken\nowner owner\n").unwrap();
        assert!(matches!(
            load_warm_manifest(&path).unwrap(),
            Recovered::Absent
        ));
    }

    #[test]
    fn unsafe_removal_paths_discard_the_warm_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("inputs");
        for name in ["/absolute", "../other", "sub/../../other", ".", ""] {
            fs::write(
                &path,
                format!(
                    "{MANIFEST_HEADER}\nowner x\n{}\t0\t0\t0\t{name}\n",
                    Digest::of(b"x").to_hex()
                ),
            )
            .unwrap();
            assert!(matches!(
                load_warm_manifest(&path).unwrap(),
                Recovered::Absent
            ));
        }
    }

    #[test]
    fn restoring_mtime_cannot_hide_an_equal_length_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input");
        fs::write(&file, "clean").unwrap();
        let time = fs::metadata(&file).unwrap().modified().unwrap();
        let m = WarmManifest::record(
            "test",
            dir.path(),
            &desired(&[("input", Digest::of(b"clean"))]),
        )
        .unwrap();
        // Allow the filesystem clock to advance even on a coarse timer tick.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&file, "dirty").unwrap();
        fs::File::open(&file).unwrap().set_modified(time).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), time);
        assert!(!m.entry(Path::new("input")).unwrap().matches_file(&file));
    }

    #[test]
    fn manifest_round_trips_with_owner_and_stat_facts() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("work");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::write(cwd.join("Cargo.toml"), b"[package]").unwrap();
        fs::write(cwd.join("src/lib.rs"), b"fn f() {}").unwrap();

        let m = WarmManifest::record(
            "cargo //pkg:ws",
            &cwd,
            &desired(&[
                ("Cargo.toml", Digest::of(b"[package]")),
                ("src/lib.rs", Digest::of(b"fn f() {}")),
            ]),
        )
        .unwrap();
        let path = dir.path().join("warm-meta/abc/inputs");
        m.save_atomic(&path).unwrap();

        match load_warm_manifest(&path).unwrap() {
            Recovered::Clean(loaded) => {
                assert_eq!(loaded.owner(), "cargo //pkg:ws");
                assert_eq!(
                    loaded.entry(&PathBuf::from("Cargo.toml")),
                    m.entry(&PathBuf::from("Cargo.toml"))
                );
                // The recorded stat facts match the live files.
                assert!(m
                    .entry(&PathBuf::from("src/lib.rs"))
                    .unwrap()
                    .matches_file(&cwd.join("src/lib.rs")));
            }
            other => panic!("expected Clean, got {other:?}"),
        }
        // Absent manifest → Absent (the "no clean baseline" signal).
        assert!(matches!(
            load_warm_manifest(&dir.path().join("warm-meta/none")).unwrap(),
            Recovered::Absent
        ));
    }

    #[test]
    fn torn_tail_degrades_to_the_good_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inputs");
        let m = WarmManifest::new(
            "owner",
            desired(&[("a", Digest::of(b"a")), ("b", Digest::of(b"b"))])
                .into_iter()
                .map(|(p, d)| {
                    (
                        p,
                        WarmEntry {
                            digest: d,
                            mtime_nanos: 1,
                            ctime_nanos: 0,
                            size: 1,
                        },
                    )
                })
                .collect(),
        );
        m.save_atomic(&path).unwrap();
        // Tear the tail: truncate mid-entry.
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, &text[..text.len() - 5]).unwrap();

        match load_warm_manifest(&path).unwrap() {
            Recovered::Degraded { value, note } => {
                assert!(note.contains("1 unparseable"));
                // The good prefix survives; the dropped entry re-places next reuse.
                assert!(value.entry(&PathBuf::from("a")).is_some());
                assert!(value.entry(&PathBuf::from("b")).is_none());
            }
            other => panic!("expected Degraded, got {other:?}"),
        }
    }

    #[test]
    fn foreign_or_headerless_manifest_is_absent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("inputs");
        fs::write(&path, "not a manifest at all\n").unwrap();
        assert!(matches!(
            load_warm_manifest(&path).unwrap(),
            Recovered::Absent
        ));
    }

    #[test]
    fn drifted_file_fails_the_stat_check() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("x.rs");
        fs::write(&f, b"v1").unwrap();
        let m = WarmManifest::record("o", dir.path(), &desired(&[("x.rs", Digest::of(b"v1"))]))
            .unwrap();
        assert!(m.entry(&PathBuf::from("x.rs")).unwrap().matches_file(&f));

        // Same content is fine after re-write? No: a rewrite moves the mtime,
        // and drift-checking is content-blind by design — re-place is the safe
        // response and the next commit re-records the fresh stat.
        fs::write(&f, b"v2").unwrap();
        assert!(!m.entry(&PathBuf::from("x.rs")).unwrap().matches_file(&f));
        // Missing file: also a mismatch (re-place).
        fs::remove_file(&f).unwrap();
        assert!(!m.entry(&PathBuf::from("x.rs")).unwrap().matches_file(&f));
    }

    #[test]
    fn parallel_inventory_matches_sequential_and_rejects_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("tree");
        let mut desired_map = BTreeMap::new();
        for i in 0..72 {
            let sub = root.join(format!("dir-{i:02}"));
            fs::create_dir_all(&sub).unwrap();
            let p = sub.join("lib.rs");
            let body = format!("pub const V: usize = {i};\n");
            fs::write(&p, &body).unwrap();
            desired_map.insert(
                PathBuf::from(format!("dir-{i:02}/lib.rs")),
                Digest::of(body.as_bytes()),
            );
        }

        let mut seq_hash = DigestHasher::new();
        let seq_bytes = inventory(&root, &mut seq_hash, 0, false).unwrap();
        let (par_digest, par_bytes) = WarmManifest::private_inventory(&root).unwrap();
        assert_eq!(par_digest, seq_hash.finalize());
        assert_eq!(par_bytes, seq_bytes);

        let recorded = WarmManifest::record("parallel-owner", &root, &desired_map).unwrap();
        assert_eq!(recorded.iter().count(), 72);
        for rel in desired_map.keys() {
            assert!(recorded.entry(rel).unwrap().matches_file(&root.join(rel)));
        }

        // Hardlink inside a parallel chunk must be rejected.
        let alias = root.join("dir-50/alias.rs");
        fs::hard_link(root.join("dir-00/lib.rs"), &alias).unwrap();
        assert!(WarmManifest::private_inventory(&root).is_err());
        fs::remove_file(&alias).unwrap();
        assert!(WarmManifest::private_inventory(&root).is_ok());

        // Symlink inside a parallel chunk must be rejected.
        let outside = dir.path().join("outside.rs");
        fs::write(&outside, b"escape").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("dir-60/link.rs")).unwrap();
        assert!(WarmManifest::private_inventory(&root).is_err());
    }

    #[test]
    fn shallow_directory_fanout_matches_sequential_digest_and_rejects_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("crates");
        for c in 0..10 {
            let sub = root.join(format!("c{c:02}/src"));
            fs::create_dir_all(&sub).unwrap();
            for m in 0..12 {
                fs::write(
                    sub.join(format!("m{m:02}.rs")),
                    format!("pub const V: u32 = {c}{m};\n"),
                )
                .unwrap();
            }
        }
        let mut seq_hash = DigestHasher::new();
        let seq_bytes = inventory(&root, &mut seq_hash, 0, false).unwrap();
        let (par_digest, par_bytes) = WarmManifest::private_inventory(&root).unwrap();
        assert_eq!(par_digest, seq_hash.finalize());
        assert_eq!(par_bytes, seq_bytes);

        let outside = dir.path().join("outside.txt");
        fs::write(&outside, b"bad").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("c07/src/link.rs")).unwrap();
        assert!(WarmManifest::private_inventory(&root).is_err());
    }
}
