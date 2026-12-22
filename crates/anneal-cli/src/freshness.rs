//! An advisory comparison of Git-visible working files. Independent of index
//! staging and commit history. A match says nothing about unselected targets.
use anneal_core::{Digest, DigestHasher};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

pub type Snapshot = BTreeMap<String, String>;

const MAX_LIST_BYTES: usize = 2_000_000;
const MAX_FILES: usize = 25_000;
const MAX_TOTAL_BYTES: u64 = 256u64 << 20;
const PARALLEL_THRESHOLD: usize = 32;
const WORKER_BATCH: usize = 16;

fn flush_used(local_pending: &mut u64, used: &AtomicU64) -> bool {
    if *local_pending == 0 {
        return true;
    }
    let delta = std::mem::take(local_pending);
    let prev = used.fetch_add(delta, Ordering::Relaxed);
    prev.saturating_add(delta) <= MAX_TOTAL_BYTES
}

fn hash_entry(
    file: &Path,
    buf: &mut [u8; 65536],
    local_pending: &mut u64,
    used: &AtomicU64,
    failed: &AtomicBool,
) -> Option<Option<String>> {
    if failed.load(Ordering::Relaxed) {
        return None;
    }
    // Open directly with O_NOFOLLOW | O_NONBLOCK to avoid a separate lstat path
    // lookup on regular files (the common case). Symlinks fail open and fall
    // back to symlink_metadata + read_link.
    let mut reader = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(None),
        Err(_) => {
            let meta = match file.symlink_metadata() {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(None),
                result => result.ok()?,
            };
            if meta.is_symlink() {
                let target = fs::read_link(file).ok()?;
                return Some(Some(format!(
                    "link:{}",
                    Digest::of(target.as_os_str().as_encoded_bytes()).to_hex()
                )));
            }
            return None;
        }
    };
    let meta = reader.metadata().ok()?;
    if !meta.is_file()
        || meta.len() > MAX_TOTAL_BYTES
        || used
            .load(Ordering::Relaxed)
            .saturating_add(*local_pending)
            .saturating_add(meta.len())
            > MAX_TOTAL_BYTES
    {
        return None;
    }
    let mut hash = DigestHasher::new();
    loop {
        if failed.load(Ordering::Relaxed) {
            return None;
        }
        let count = reader.read(buf).ok()?;
        if count == 0 {
            break;
        }
        *local_pending = local_pending.saturating_add(count as u64);
        if *local_pending >= 65536 && !flush_used(local_pending, used) {
            return None;
        }
        hash.update(&buf[..count]);
    }
    let mode = if meta.permissions().mode() & 0o111 != 0 {
        "x"
    } else {
        "f"
    };
    Some(Some(format!("{mode}:{}", hash.finalize().to_hex())))
}

/// Verify that every directory component of `rel_parent` under canonical `root`
/// is a real (non-symlink) directory, caching verified and missing relative
/// prefixes to avoid repeated `realpath` syscalls per directory.
fn validate_parent_dir(
    root: &Path,
    rel_parent: &Path,
    valid_dirs: &mut HashSet<PathBuf>,
    missing_dirs: &mut HashSet<PathBuf>,
) -> Option<bool> {
    if rel_parent.as_os_str().is_empty() || valid_dirs.contains(rel_parent) {
        return Some(true);
    }
    if missing_dirs.contains(rel_parent) {
        return Some(false);
    }
    let mut rel_cur = PathBuf::new();
    let mut abs_cur = root.to_path_buf();
    for comp in rel_parent.components() {
        rel_cur.push(comp);
        abs_cur.push(comp);
        if valid_dirs.contains(&rel_cur) {
            continue;
        }
        if missing_dirs.contains(&rel_cur) {
            missing_dirs.insert(rel_parent.to_path_buf());
            return Some(false);
        }
        match abs_cur.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                valid_dirs.insert(rel_cur.clone());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                missing_dirs.insert(rel_cur);
                missing_dirs.insert(rel_parent.to_path_buf());
                return Some(false);
            }
            _ => return None,
        }
    }
    Some(true)
}

// Bound both the work on verify's hot path and the single snapshot kept in
// the journal. Any incomplete inventory means "unknown", never "current".
pub fn capture(root: &Path) -> Option<Snapshot> {
    if !anneal_query::changes::has_git_worktree(root).ok()? {
        return None;
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            ".",
            ":(exclude).anneal/",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut data = vec![];
    let n = child
        .stdout
        .take()?
        .take((MAX_LIST_BYTES + 1) as u64)
        .read_to_end(&mut data);
    if !child.wait().ok()?.success() || n.ok()? > MAX_LIST_BYTES {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let mut valid_dirs = HashSet::new();
    let mut missing_dirs = HashSet::new();
    let mut entries: Vec<(&str, PathBuf)> = Vec::new();
    for name in std::str::from_utf8(&data)
        .ok()?
        .split('\0')
        .filter(|s| !s.is_empty())
    {
        let rel = Path::new(name);
        if rel.starts_with(".anneal") {
            continue;
        }
        if entries.len() >= MAX_FILES
            || !rel.components().all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let rel_parent = rel.parent().unwrap_or_else(|| Path::new(""));
        if !validate_parent_dir(&root, rel_parent, &mut valid_dirs, &mut missing_dirs)? {
            continue;
        }
        entries.push((name, root.join(rel)));
    }

    let used = AtomicU64::new(0);
    let failed = AtomicBool::new(false);
    let mut files = Snapshot::new();

    if entries.len() < PARALLEL_THRESHOLD {
        let mut buf = [0u8; 65536];
        let mut local_pending = 0u64;
        for (name, file) in entries {
            match hash_entry(&file, &mut buf, &mut local_pending, &used, &failed) {
                Some(Some(key)) => {
                    files.insert(name.to_owned(), key);
                }
                Some(None) => {}
                None => return None,
            }
        }
        if !flush_used(&mut local_pending, &used) || used.load(Ordering::Relaxed) > MAX_TOTAL_BYTES
        {
            return None;
        }
        return Some(files);
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(entries.len() / WORKER_BATCH)
        .max(1);
    let next = AtomicUsize::new(0);
    let entries_ref = entries.as_slice();
    let chunks: Vec<Option<Vec<(String, String)>>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let used = &used;
                let failed = &failed;
                let next = &next;
                s.spawn(move || {
                    let mut buf = [0u8; 65536];
                    let mut local_pending = 0u64;
                    let mut out = Vec::with_capacity(entries_ref.len() / threads + WORKER_BATCH);
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            return None;
                        }
                        let start = next.fetch_add(WORKER_BATCH, Ordering::Relaxed);
                        if start >= entries_ref.len() {
                            break;
                        }
                        let end = (start + WORKER_BATCH).min(entries_ref.len());
                        for (name, file) in &entries_ref[start..end] {
                            match hash_entry(file, &mut buf, &mut local_pending, used, failed) {
                                Some(Some(key)) => out.push(((*name).to_owned(), key)),
                                Some(None) => {}
                                None => {
                                    failed.store(true, Ordering::Relaxed);
                                    return None;
                                }
                            }
                        }
                    }
                    if !flush_used(&mut local_pending, used) {
                        failed.store(true, Ordering::Relaxed);
                        return None;
                    }
                    Some(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().ok().flatten())
            .collect()
    });
    if failed.load(Ordering::Relaxed) || used.load(Ordering::Relaxed) > MAX_TOTAL_BYTES {
        return None;
    }
    for chunk in chunks {
        let items = chunk?;
        for (name, key) in items {
            files.insert(name, key);
        }
    }
    Some(files)
}

pub fn compare(root: &Path, old: Option<&Snapshot>) -> Value {
    let unknown = || json!({"state":"unknown","changed_files":[],"count":null});
    let Some(old) = old else { return unknown() };
    let Some(current) = capture(root) else {
        return unknown();
    };
    let mut changes: Vec<&String> = Vec::new();
    for (k, v) in old {
        if current.get(k) != Some(v) {
            changes.push(k);
        }
    }
    for k in current.keys() {
        if !old.contains_key(k) {
            changes.push(k);
        }
    }
    changes.sort();
    json!({"state":if changes.is_empty(){"current"}else{"stale"},"count":changes.len(),
        "changed_files":changes.iter().take(32).collect::<Vec<_>>()})
}

// Limit this diagnostic to edited source files whose bytes did not enter
// any selected action directly. A directory input could hide that evidence.
pub fn unconsumed(
    snapshot: Option<&Snapshot>,
    changed: &[std::path::PathBuf],
    actions: &[anneal_action::Action],
    warnings: &mut Vec<Value>,
) {
    use anneal_action::{ArtifactKind, InputSource};
    let Some(files) = snapshot else { return };
    if actions.is_empty() || changed.is_empty() || warnings.len() >= 64 {
        return;
    }
    // Parse digests only for candidate changed source files (typically a handful),
    // avoiding hex-string heap allocations across every input of every action.
    let mut candidates: Vec<(&str, Digest)> = Vec::new();
    let mut needed: HashSet<Digest> = HashSet::new();
    for path in changed {
        let Some(name) = path.to_str() else { continue };
        if !matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "py" | "pyi" | "ts" | "tsx" | "js" | "jsx" | "sh" | "ncl")
        ) {
            continue;
        }
        let Some(value) = files.get(name) else {
            continue;
        };
        if value.starts_with("link:") {
            continue;
        }
        let Some(hex) = value.get(2..) else { continue };
        let Ok(digest) = Digest::from_hex(hex) else {
            continue;
        };
        needed.insert(digest);
        candidates.push((name, digest));
    }
    if candidates.is_empty() {
        return;
    }
    let mut matched: HashSet<Digest> = HashSet::with_capacity(needed.len());
    for input in actions.iter().flat_map(|a| a.inputs().values()) {
        if let InputSource::Blob(digest) = input.source {
            if input.kind == ArtifactKind::Tree {
                return;
            }
            if needed.contains(&digest) {
                matched.insert(digest);
            }
        }
    }
    let mut warned: HashSet<String> = warnings
        .iter()
        .filter_map(|w| w["path"].as_str().map(str::to_owned))
        .collect();
    for (name, digest) in candidates {
        if warnings.len() >= 64 {
            break;
        }
        if matched.contains(&digest) || !warned.insert(name.to_owned()) {
            continue;
        }
        warnings.push(json!({"code":"no_direct_input","path":name,"message":format!("No selected action takes {} as a direct input. Check declared sources and verification scope.",name.escape_debug())}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_init_and_commit(root: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@anneal.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "gc.auto=0",
                ])
                .args(args)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
    }

    #[test]
    fn parallel_capture_hashes_files_modes_symlinks_and_rejects_dir_symlink_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for i in 0..64 {
            let p = root.join(format!("pkg/g{:02}/f_{i:03}.txt", i / 8));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, format!("content-{i:03}\n")).unwrap();
        }
        let script = root.join("bin/run.sh");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("f_000.txt", root.join("pkg/g00/alias.txt")).unwrap();
        std::os::unix::fs::symlink("missing_target", root.join("pkg/g00/dangling.txt")).unwrap();
        git_init_and_commit(root);

        let snap = capture(root).expect("capture should succeed");
        assert_eq!(snap.len(), 67);
        assert!(snap["bin/run.sh"].starts_with("x:"));
        assert!(snap["pkg/g00/f_000.txt"].starts_with("f:"));
        assert!(snap["pkg/g00/alias.txt"].starts_with("link:"));
        assert!(snap["pkg/g00/dangling.txt"].starts_with("link:"));
        assert_eq!(compare(root, Some(&snap))["state"], "current");

        // Edit file content, flip mode, and delete a tracked file.
        fs::write(root.join("pkg/g03/f_025.txt"), "edited\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_file(root.join("pkg/g07/f_063.txt")).unwrap();
        let diff = compare(root, Some(&snap));
        assert_eq!(diff["state"], "stale");
        assert_eq!(diff["count"], 3);
        let changed: Vec<&str> = diff["changed_files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            changed,
            vec!["bin/run.sh", "pkg/g03/f_025.txt", "pkg/g07/f_063.txt"]
        );

        // Replacing a tracked parent directory with a symlink must fail closed (`None`).
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("f_000.txt"), "escaped").unwrap();
        fs::remove_dir_all(root.join("pkg/g00")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("pkg/g00")).unwrap();
        assert!(
            capture(root).is_none(),
            "symlinked parent directory must fail closed"
        );
    }
}
