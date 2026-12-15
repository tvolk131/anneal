//! An advisory comparison of Git-visible working files. Independent of index
//! staging and commit history. A match says nothing about unselected targets.
use anneal_core::{Digest, DigestHasher};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
    process::{Command, Stdio},
};

pub type Snapshot = BTreeMap<String, String>;

// Bound both the work on verify's hot path and the single snapshot kept in
// the journal. Any incomplete inventory means "unknown", never "current".
pub fn capture(root: &Path) -> Option<Snapshot> {
    let mut child = Command::new("git")
        .current_dir(root)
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
    let n = child.stdout.take()?.take(2_000_001).read_to_end(&mut data);
    if !child.wait().ok()?.success() || n.ok()? > 2_000_000 {
        return None;
    }
    let mut files = Snapshot::new();
    let mut remaining = 256u64 << 20;
    let mut buf = [0; 65536];
    let root = root.canonicalize().ok()?;
    let mut dirs = BTreeSet::new();
    for name in std::str::from_utf8(&data)
        .ok()?
        .split('\0')
        .filter(|s| !s.is_empty())
    {
        let rel = Path::new(name);
        if rel.starts_with(".anneal") {
            continue;
        }
        if files.len() >= 25000 || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return None;
        }
        let file = root.join(rel);
        let parent = file.parent()?;
        if dirs.insert(parent.to_owned()) {
            match parent.canonicalize() {
                Ok(dir) if dir == parent => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                _ => return None,
            }
        }
        let meta = match file.symlink_metadata() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result.ok()?,
        };
        let key = if meta.is_symlink() {
            format!(
                "link:{}",
                Digest::of(fs::read_link(file).ok()?.as_os_str().as_encoded_bytes()).to_hex()
            )
        } else {
            if !meta.is_file() || meta.len() > remaining {
                return None;
            }
            let mut reader = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(file)
                .ok()?;
            let mut hash = DigestHasher::new();
            loop {
                let count = reader.read(&mut buf).ok()?;
                if count == 0 {
                    break;
                }
                remaining = remaining.checked_sub(count as u64)?;
                hash.update(&buf[..count]);
            }
            let mode = if meta.permissions().mode() & 0o111 != 0 {
                "x"
            } else {
                "f"
            };
            format!("{mode}:{}", hash.finalize().to_hex())
        };
        files.insert(name.to_owned(), key);
    }
    Some(files)
}

pub fn compare(root: &Path, old: Option<&Snapshot>) -> Value {
    let unknown = || json!({"state":"unknown","changed_files":[],"count":null});
    let Some(old) = old else { return unknown() };
    let Some(current) = capture(root) else {
        return unknown();
    };
    let changes = old
        .keys()
        .chain(current.keys())
        .filter(|k| old.get(*k) != current.get(*k))
        .collect::<BTreeSet<_>>();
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
    if actions.is_empty() || changed.is_empty() {
        return;
    }
    let mut inputs = BTreeSet::new();
    for input in actions.iter().flat_map(|a| a.inputs().values()) {
        if let InputSource::Blob(digest) = input.source {
            if input.kind == ArtifactKind::Tree {
                return;
            }
            inputs.insert(digest.to_hex());
        }
    }
    for path in changed {
        if warnings.len() >= 64 {
            break;
        }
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
        if value.starts_with("link:")
            || inputs.contains(&value[2..])
            || warnings.iter().any(|w| w["path"] == name)
        {
            continue;
        }
        warnings.push(json!({"code":"no_direct_input","path":name,"message":format!("No selected action takes {} as a direct input. Check declared sources and verification scope.",name.escape_debug())}));
    }
}
