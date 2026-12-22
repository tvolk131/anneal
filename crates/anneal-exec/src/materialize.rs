//! Materializing routed files into the working tree (`anneal materialize`).
//!
//! Builds put their outputs in the CAS; native tools (`cargo run`,
//! rust-analyzer) read the working tree. [`MaterializeStore`] bridges the two:
//! it parks the generated files a target's build consumes at tree-shaped
//! paths (its routed data) at those destinations and records
//! every write in a manifest (`materialized`, under the store root next to the
//! CAS), so the operation is idempotent, prunable, and reversible.
//!
//! Three invariants govern every mutation:
//!
//! * **Never clobber what anneal didn't write.** A destination that exists but
//!   is absent from the manifest — or whose content drifted from the recorded
//!   digest (the user edited it) — is refused, not overwritten (`force`
//!   overrides).
//! * **Never rewrite identical bytes.** A fresh mtime on unchanged content
//!   triggers spurious native-tool rebuilds — the exact waste materialization
//!   exists to remove. An up-to-date destination is left untouched.
//! * **Removal is digest-guarded.** `clean` (and orphan pruning on re-apply)
//!   deletes a file only while its content still matches the manifest; an
//!   edited file is reported and left in place.
//!
//! Materialized files are written **read-only**: they are generated, and the
//! editable thing is the source they came from. They must also stay invisible
//! to anneal itself — the manifest's path set feeds the analyzer's source-walk
//! exclusion, so a tree copy can never shadow the producing action's declared
//! output (an analysis-time hard error) or perturb snapshot keys. The routed
//! action edge remains the only real input.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anneal_cas::Cas;
use anneal_core::Digest;

const MANIFEST_HEADER: &str = "anneal-materialized v1";
/// Written only when an entry needs a kind (an executable file or a symlink),
/// so a manifest of plain files stays readable by older releases.
const MANIFEST_HEADER_V2: &str = "anneal-materialized v2";
/// Domain separator for a symlink's identity: no regular file shares the
/// manifest kind, and the digest commits to the exact link text.
const SYMLINK_DIGEST_DOMAIN: &[u8] = b"anneal-materialized-symlink-v1\0";

/// What a materialized destination is. File modes are part of fidelity: an
/// upstream script must stay executable in the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// Read-only regular file (0o444).
    File,
    /// Read-only executable regular file (0o555).
    Executable,
    /// A relative symlink. The caller has already proven it contained in its
    /// tree; the store re-checks it against the workspace root.
    Symlink(String),
}

impl EntryKind {
    pub fn tag(&self) -> Tag {
        match self {
            EntryKind::File => Tag::File,
            EntryKind::Executable => Tag::Executable,
            EntryKind::Symlink(_) => Tag::Symlink,
        }
    }
}

/// The manifest's record of an entry's kind (a link's text is committed to by
/// its digest, so the manifest never stores it).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tag {
    File,
    Executable,
    Symlink,
}

impl Tag {
    fn as_str(self) -> &'static str {
        match self {
            Tag::File => "file",
            Tag::Executable => "exec",
            Tag::Symlink => "link",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "file" => Some(Tag::File),
            "exec" => Some(Tag::Executable),
            "link" => Some(Tag::Symlink),
            _ => None,
        }
    }

    pub fn is_file(self) -> bool {
        matches!(self, Tag::File | Tag::Executable)
    }
}

/// One generated destination to materialize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generated {
    /// Destination, relative to the workspace root.
    pub path: PathBuf,
    /// Content digest of a file, or [`symlink_digest`] of a link's text.
    pub digest: Digest,
    pub kind: EntryKind,
}

impl Generated {
    pub fn file(path: PathBuf, digest: Digest, executable: bool) -> Self {
        let kind = if executable {
            EntryKind::Executable
        } else {
            EntryKind::File
        };
        Generated { path, digest, kind }
    }

    pub fn symlink(path: PathBuf, target: String) -> Self {
        Generated {
            path,
            digest: symlink_digest(&target),
            kind: EntryKind::Symlink(target),
        }
    }
}

/// The identity of a symlink with this exact target text.
pub fn symlink_digest(target: &str) -> Digest {
    let mut bytes = SYMLINK_DIGEST_DOMAIN.to_vec();
    bytes.extend_from_slice(target.as_bytes());
    Digest::of(&bytes)
}

/// One materialized file: where it was written, which target provided it, and
/// the content digest at write time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedEntry {
    /// Destination, relative to the workspace root.
    pub path: PathBuf,
    /// The consuming target's canonical label (whose routed data this is).
    pub label: String,
    /// The content digest written (and expected back on removal).
    pub digest: Digest,
    /// Regular file, executable file, or symlink.
    pub tag: Tag,
}

/// The tree's current relationship to a manifest entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeState {
    /// The file's content still matches the manifest digest.
    Intact,
    /// The file exists but its content drifted — the user edited it.
    Edited,
    /// The file is gone.
    Missing,
}

/// A path a mutation deliberately left untouched, and why.
#[derive(Debug, Clone)]
pub struct Refusal {
    pub path: PathBuf,
    pub reason: String,
}

/// What [`MaterializeStore::apply`] did.
#[derive(Debug, Default)]
pub struct ApplyReport {
    pub written: Vec<PathBuf>,
    pub unchanged: Vec<PathBuf>,
    /// Previously materialized by this label, no longer routed — removed.
    pub pruned: Vec<PathBuf>,
    pub refused: Vec<Refusal>,
}

/// What [`MaterializeStore::clean`] did.
#[derive(Debug, Default)]
pub struct CleanReport {
    pub removed: Vec<PathBuf>,
    pub refused: Vec<Refusal>,
}

/// What [`MaterializeStore::check`] found.
#[derive(Debug, Default)]
pub struct CheckReport {
    /// Tree content already matches what the target provides.
    pub fresh: Vec<PathBuf>,
    /// Missing, content-drifted, or orphaned (no longer routed).
    pub stale: Vec<PathBuf>,
}

/// What currently occupies a destination, observed without following links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Observed {
    Missing,
    File {
        digest: Digest,
        executable: bool,
    },
    Symlink(Digest),
    /// A directory, socket, or other entry anneal never writes.
    Other,
}

impl Observed {
    fn matches(self, digest: Digest, tag: Tag) -> bool {
        match (self, tag) {
            (Observed::File { digest: d, .. }, Tag::File | Tag::Executable)
            | (Observed::Symlink(d), Tag::Symlink) => d == digest,
            _ => false,
        }
    }

    /// Exact fidelity: kind, bytes, and (for files) the executable bit.
    fn is_exactly(self, digest: Digest, tag: Tag) -> bool {
        self.matches(digest, tag)
            && match self {
                Observed::File { executable, .. } => executable == (tag == Tag::Executable),
                _ => true,
            }
    }
}

#[derive(Debug, Clone)]
struct Record {
    label: String,
    digest: Digest,
    tag: Tag,
}

/// The manifest of materialized files plus the operations over it. All
/// mutations save the manifest (atomically, tmp + rename) before returning.
pub struct MaterializeStore {
    workspace_root: PathBuf,
    manifest_path: PathBuf,
    /// Workspace-relative destination → (consuming label, written digest, kind).
    entries: BTreeMap<PathBuf, Record>,
}

impl MaterializeStore {
    /// Open the manifest under `local_root` (the machine-local half of the
    /// `.anneal` store, where materialization ownership lives); a missing
    /// manifest is an empty one. Destinations resolve under `workspace_root`.
    pub fn open(
        local_root: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
    ) -> io::Result<Self> {
        let manifest_path = local_root.into().join("materialized");
        let entries = match fs::read_to_string(&manifest_path) {
            Ok(text) => parse_manifest(&text)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        Ok(MaterializeStore {
            workspace_root: workspace_root.into(),
            manifest_path,
            entries,
        })
    }

    /// Workspace-relative paths of every materialized file — the analyzer's
    /// source-walk exclusion set.
    pub fn paths(&self) -> BTreeSet<PathBuf> {
        self.entries.keys().cloned().collect()
    }

    /// Every manifest entry, ordered by path.
    pub fn entries(&self) -> Vec<MaterializedEntry> {
        self.entries
            .iter()
            .map(|(path, record)| MaterializedEntry {
                path: path.clone(),
                label: record.label.clone(),
                digest: record.digest,
                tag: record.tag,
            })
            .collect()
    }

    /// The tree's current state for a manifest entry. Never follows a link:
    /// a materialized file replaced by a symlink is an edit, not its target.
    pub fn tree_state(&self, entry: &MaterializedEntry) -> io::Result<TreeState> {
        Ok(match observe(&self.workspace_root.join(&entry.path))? {
            Observed::Missing => TreeState::Missing,
            cur if cur.matches(entry.digest, entry.tag) => TreeState::Intact,
            _ => TreeState::Edited,
        })
    }

    /// Write `label`'s routed regular files (see [`Self::apply_entries`]).
    pub fn apply(
        &mut self,
        label: &str,
        files: &[(PathBuf, Digest)],
        cas: &Cas,
        force: bool,
    ) -> io::Result<ApplyReport> {
        self.apply_entries(label, &plain_files(files), cas, force)
    }

    /// Write `label`'s routed entries into the tree. Per destination: identical
    /// content is left untouched; a file anneal wrote (tree content still
    /// matches the manifest) is rewritten in place; anything else is refused
    /// unless `force`. Entries this label previously materialized but no longer
    /// routes are pruned under the digest guard first, so a directory that
    /// became a link (or the reverse) can be replaced in one apply.
    ///
    /// Containment: every destination is a normal relative path; no write ever
    /// passes through an existing symlink (each parent is checked with
    /// `lstat`, files and links are published by rename); a symlink's text is
    /// relative and stays inside the workspace; and no entry of the same apply
    /// may live below a symlink entry. Regular files are written before links.
    pub fn apply_entries(
        &mut self,
        label: &str,
        entries: &[Generated],
        cas: &Cas,
        force: bool,
    ) -> io::Result<ApplyReport> {
        let mut report = ApplyReport::default();
        let desired: BTreeSet<&Path> = entries.iter().map(|e| e.path.as_path()).collect();
        validate_plan(entries)?;

        // Prune this label's orphans (a renamed `out`, a removed provider file)
        // so stale generated files don't accumulate invisibly.
        let orphans: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|(path, record)| record.label == label && !desired.contains(path.as_path()))
            .map(|(path, _)| path.clone())
            .collect();
        for path in orphans {
            match self.remove_guarded(&path, force)? {
                Removal::Removed | Removal::AlreadyGone => report.pruned.push(path),
                Removal::Edited => report.refused.push(Refusal {
                    path,
                    reason: "no longer routed, but edited since materialized — left in place \
                             (use --force to remove)"
                        .to_owned(),
                }),
            }
        }

        let (files, links): (Vec<&Generated>, Vec<&Generated>) = entries
            .iter()
            .partition(|e| !matches!(e.kind, EntryKind::Symlink(_)));
        for entry in files.into_iter().chain(links) {
            self.apply_one(label, entry, cas, force, &mut report)?;
        }

        self.save()?;
        Ok(report)
    }

    fn apply_one(
        &mut self,
        label: &str,
        entry: &Generated,
        cas: &Cas,
        force: bool,
        report: &mut ApplyReport,
    ) -> io::Result<()> {
        let path = &entry.path;
        let tag = entry.kind.tag();
        let refuse = |report: &mut ApplyReport, reason: String| {
            report.refused.push(Refusal {
                path: path.clone(),
                reason,
            })
        };
        let recorded = self.entries.get(path).cloned();

        // A path already claimed by a different target is a collision, not
        // an update — two targets fighting over one destination.
        if let Some(record) = &recorded {
            if record.label != label && !force {
                refuse(
                    report,
                    format!(
                        "already materialized by {} (use --force to take over)",
                        record.label
                    ),
                );
                return Ok(());
            }
        }
        if let Some(reason) = unsafe_parent(&self.workspace_root, path)? {
            refuse(report, reason);
            return Ok(());
        }
        let dest = self.workspace_root.join(path);
        let record = Record {
            label: label.to_owned(),
            digest: entry.digest,
            tag,
        };
        let cur = observe(&dest)?;
        // Right bytes (and mode) already on disk — ours, or an identical user
        // copy we can safely adopt: record it, touch nothing.
        if cur.is_exactly(entry.digest, tag) {
            self.entries.insert(path.clone(), record);
            report.unchanged.push(path.clone());
            return Ok(());
        }
        let ours = recorded
            .as_ref()
            .is_some_and(|r| cur.matches(r.digest, r.tag));
        match cur {
            Observed::Other => {
                refuse(
                    report,
                    "exists and is not a regular file or symlink".to_owned(),
                );
                return Ok(());
            }
            Observed::Missing => {}
            _ if ours || force => {}
            _ => {
                let reason = if recorded.is_some() {
                    "edited since materialized (use --force to overwrite)"
                } else {
                    "exists but was not written by anneal (use --force to overwrite)"
                };
                refuse(report, reason.to_owned());
                return Ok(());
            }
        }
        match &entry.kind {
            // Same bytes, only the mode drifted (a file from before modes were
            // preserved): fix the mode in place and keep the mtime.
            EntryKind::File | EntryKind::Executable if matches!(cur, Observed::File { digest, .. } if digest == entry.digest) =>
            {
                fs::set_permissions(&dest, fs::Permissions::from_mode(file_mode(tag)))?;
            }
            EntryKind::File | EntryKind::Executable => {
                write_blob(cas, entry.digest, &dest, tag == Tag::Executable)?
            }
            EntryKind::Symlink(target) => {
                validate_link_target(path, target)?;
                write_link(target, &dest)?;
            }
        }
        self.entries.insert(path.clone(), record);
        report.written.push(path.clone());
        Ok(())
    }

    /// Compare `label`'s routed regular files against the tree without writing.
    pub fn check(&self, label: &str, files: &[(PathBuf, Digest)]) -> io::Result<CheckReport> {
        self.check_entries(label, &plain_files(files))
    }

    /// Compare `label`'s routed entries (kind, bytes, link text and executable
    /// bit) against the tree without writing.
    pub fn check_entries(&self, label: &str, entries: &[Generated]) -> io::Result<CheckReport> {
        let mut report = CheckReport::default();
        let desired: BTreeSet<&Path> = entries.iter().map(|e| e.path.as_path()).collect();
        for entry in entries {
            validate_tree_path(&entry.path)?;
            let fresh = unsafe_parent(&self.workspace_root, &entry.path)?.is_none()
                && observe(&self.workspace_root.join(&entry.path))?
                    .is_exactly(entry.digest, entry.kind.tag());
            if fresh {
                report.fresh.push(entry.path.clone());
            } else {
                report.stale.push(entry.path.clone());
            }
        }
        for (path, record) in &self.entries {
            if record.label == label && !desired.contains(path.as_path()) {
                report.stale.push(path.clone()); // orphan: apply would prune it
            }
        }
        Ok(report)
    }

    /// Remove materialized files — all of them, or only `label`'s.
    pub fn clean(&mut self, label: Option<&str>, force: bool) -> io::Result<CleanReport> {
        let selected: Vec<PathBuf> = self
            .entries
            .iter()
            .filter(|(_, record)| label.is_none_or(|want| record.label == want))
            .map(|(path, _)| path.clone())
            .collect();
        let mut report = CleanReport::default();
        for path in selected {
            match self.remove_guarded(&path, force)? {
                Removal::Removed | Removal::AlreadyGone => report.removed.push(path),
                Removal::Edited => report.refused.push(Refusal {
                    path,
                    reason: "edited since materialized — left in place (use --force to remove)"
                        .to_owned(),
                }),
            }
        }
        self.save()?;
        Ok(report)
    }

    /// Remove one entry's file iff its content still matches the manifest (or
    /// `force`). An edited file keeps both the file and its manifest entry, so
    /// it stays visible to `--list` and excluded from source walks. Removal
    /// unlinks the entry itself (a symlink, never its target) and never
    /// reaches through a symlinked parent.
    fn remove_guarded(&mut self, path: &Path, force: bool) -> io::Result<Removal> {
        let Some(record) = self.entries.get(path) else {
            return Ok(Removal::AlreadyGone);
        };
        validate_tree_path(path)?;
        if unsafe_parent(&self.workspace_root, path)?.is_some() {
            return Ok(Removal::Edited);
        }
        let dest = self.workspace_root.join(path);
        match observe(&dest)? {
            Observed::Missing => {
                self.entries.remove(path);
                Ok(Removal::AlreadyGone)
            }
            Observed::Other => Ok(Removal::Edited),
            cur if cur.matches(record.digest, record.tag) || force => {
                fs::remove_file(&dest)?;
                self.entries.remove(path);
                Ok(Removal::Removed)
            }
            _ => Ok(Removal::Edited),
        }
    }

    /// Persist the manifest: tmp + rename, the action-cache idiom.
    fn save(&self) -> io::Result<()> {
        // Crash-injection point: after the tree writes, before the ownership
        // record publishes them — the "orphan materialized file" crash state
        // (`--check` and re-apply reconcile it; the never-clobber rule means
        // an unowned file is refused, never silently overwritten).
        anneal_core::crash_point("materialize-write");
        let typed = self.entries.values().any(|r| r.tag != Tag::File);
        let mut text = String::from(if typed {
            MANIFEST_HEADER_V2
        } else {
            MANIFEST_HEADER
        });
        text.push('\n');
        for (path, record) in &self.entries {
            if typed {
                text.push_str(&format!(
                    "{} {} {} {}\n",
                    record.digest.to_hex(),
                    record.tag.as_str(),
                    record.label,
                    path.display()
                ));
            } else {
                text.push_str(&format!(
                    "{} {} {}\n",
                    record.digest.to_hex(),
                    record.label,
                    path.display()
                ));
            }
        }
        if let Some(parent) = self.manifest_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self
            .manifest_path
            .with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, text)?;
        match fs::rename(&tmp, &self.manifest_path) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }
}

enum Removal {
    Removed,
    AlreadyGone,
    Edited,
}

fn plain_files(files: &[(PathBuf, Digest)]) -> Vec<Generated> {
    files
        .iter()
        .map(|(path, digest)| Generated::file(path.clone(), *digest, false))
        .collect()
}

fn file_mode(tag: Tag) -> u32 {
    if tag == Tag::Executable {
        0o555
    } else {
        0o444
    }
}

/// Whole-plan checks before any mutation: valid destinations, no duplicates,
/// valid link text, and no entry below a symlink entry (which would turn a
/// later write into a write through the new link).
fn validate_plan(entries: &[Generated]) -> io::Result<()> {
    let mut kinds: BTreeMap<&Path, bool> = BTreeMap::new();
    for entry in entries {
        validate_tree_path(&entry.path)?;
        let is_link = matches!(entry.kind, EntryKind::Symlink(_));
        if let EntryKind::Symlink(target) = &entry.kind {
            validate_link_target(&entry.path, target)?;
            if symlink_digest(target) != entry.digest {
                return Err(invalid_input(format!(
                    "symlink `{}` digest does not match its target",
                    entry.path.display()
                )));
            }
        }
        if kinds.insert(&entry.path, is_link).is_some() {
            return Err(invalid_input(format!(
                "duplicate materialize destination `{}`",
                entry.path.display()
            )));
        }
    }
    for path in kinds.keys() {
        if let Some(link) = path
            .ancestors()
            .skip(1)
            .find(|p| kinds.get(p) == Some(&true))
        {
            return Err(invalid_input(format!(
                "materialize destination `{}` is below symlink `{}`",
                path.display(),
                link.display()
            )));
        }
    }
    Ok(())
}

fn invalid_input(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// A link written into the checkout must be relative and, resolved lexically
/// from its own directory, stay inside the workspace. (Physical containment
/// within its source tree is the caller's [`crate::tree::link_risk`] check;
/// this is the store's independent backstop.)
fn validate_link_target(path: &Path, target: &str) -> io::Result<()> {
    let bad = |why: &str| {
        Err(invalid_input(format!(
            "refusing symlink `{}` -> `{target}`: {why}",
            path.display()
        )))
    };
    if target.is_empty() || target.contains('\0') {
        return bad("malformed target");
    }
    if Path::new(target).is_absolute() {
        return bad("absolute target");
    }
    let mut depth = path.components().count().saturating_sub(1);
    for part in Path::new(target).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                depth = match depth.checked_sub(1) {
                    Some(d) => d,
                    None => return bad("target escapes the workspace"),
                }
            }
            Component::Normal(name) => {
                if depth == 0
                    && (name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".anneal"))
                {
                    return bad("target names workspace metadata");
                }
                depth += 1;
            }
            _ => return bad("absolute target"),
        }
    }
    Ok(())
}

/// Observe a destination without following a final symlink.
fn observe(path: &Path) -> io::Result<Observed> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Observed::Missing),
        Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(Observed::Missing),
        Err(e) => return Err(e),
    };
    let ft = meta.file_type();
    if ft.is_symlink() {
        let target = fs::read_link(path)?;
        return Ok(Observed::Symlink(symlink_digest(&target.to_string_lossy())));
    }
    if !ft.is_file() {
        return Ok(Observed::Other);
    }
    // O_NOFOLLOW: a racing swap to a symlink fails instead of reading through.
    let mut opts = fs::OpenOptions::new();
    opts.read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut file = opts.open(path)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes)?;
    Ok(Observed::File {
        digest: Digest::of(&bytes),
        executable: meta.permissions().mode() & 0o111 != 0,
    })
}

/// `Some(reason)` if any existing parent of `path` (below the workspace root)
/// is a symlink or a non-directory. Writes and removals never traverse one.
fn unsafe_parent(root: &Path, path: &Path) -> io::Result<Option<String>> {
    let mut cur = root.to_path_buf();
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    for part in parent.components() {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Ok(Some(format!(
                    "parent `{}` is a symlink; refusing to write through it",
                    cur.strip_prefix(root).unwrap_or(&cur).display()
                )))
            }
            Ok(meta) if !meta.is_dir() => {
                return Ok(Some(format!(
                    "parent `{}` is not a directory",
                    cur.strip_prefix(root).unwrap_or(&cur).display()
                )))
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

/// Create missing parents one component at a time, refusing to traverse any
/// symlink (including one raced in after [`unsafe_parent`]).
fn create_parents(dest: &Path) -> io::Result<()> {
    let Some(parent) = dest.parent() else {
        return Ok(());
    };
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{}` is not a directory", parent.display()),
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    create_parents(parent)?;
    match fs::create_dir(parent) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if fs::symlink_metadata(parent)?.is_dir() {
                Ok(())
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    }
}

/// Write the CAS blob to `dest`, read-only (0o444, or 0o555 for an executable),
/// via a same-directory temporary and an atomic rename that replaces the
/// destination name itself (never a file a symlink points to).
fn write_blob(cas: &Cas, digest: Digest, dest: &Path, executable: bool) -> io::Result<()> {
    let bytes = cas.get(&digest)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("blob {digest} is not in the CAS"),
        )
    })?;
    create_parents(dest)?;
    let parent = dest.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::Builder::new()
        .prefix(".anneal-materialize.")
        .tempfile_in(parent)?;
    tmp.write_all(&bytes)?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(if executable {
            0o555
        } else {
            0o444
        }))?;
    tmp.persist(dest).map_err(|e| e.error)?;
    Ok(())
}

/// Publish a symlink at `dest` by creating it under a unique sibling name and
/// renaming it over the destination.
fn write_link(target: &str, dest: &Path) -> io::Result<()> {
    create_parents(dest)?;
    let parent = dest.parent().unwrap_or(Path::new("."));
    for attempt in 0..16u32 {
        let tmp = parent.join(format!(
            ".anneal-materialize-link.{}.{attempt}",
            std::process::id()
        ));
        match std::os::unix::fs::symlink(target, &tmp) {
            Ok(()) => {
                return fs::rename(&tmp, dest).inspect_err(|_| {
                    let _ = fs::remove_file(&tmp);
                });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("could not stage symlink for `{}`", dest.display()),
    ))
}

/// Destinations must stay inside the workspace: relative, normal components only.
fn validate_tree_path(path: &Path) -> io::Result<()> {
    let ok = !path.as_os_str().is_empty()
        && path.components().all(|c| matches!(c, Component::Normal(_)));
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "materialize destination `{}` must be a relative path inside the workspace",
                path.display()
            ),
        ))
    }
}

fn parse_manifest(text: &str) -> io::Result<BTreeMap<PathBuf, Record>> {
    let invalid = |msg: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("materialize manifest: {msg}"),
        )
    };
    let mut lines = text.lines();
    let typed = match lines.next() {
        Some(MANIFEST_HEADER) => false,
        Some(MANIFEST_HEADER_V2) => true,
        _ => return Err(invalid(format!("missing `{MANIFEST_HEADER}` header"))),
    };
    let mut entries = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        // v1 `<digest> <label> <path>`, v2 `<digest> <kind> <label> <path>`
        // — path last, since labels never contain spaces but paths may.
        let mut parts = line.splitn(if typed { 4 } else { 3 }, ' ');
        let hex = parts.next();
        let tag = if typed {
            match parts.next().map(Tag::parse) {
                Some(Some(tag)) => Some(tag),
                _ => return Err(invalid(format!("entry `{line}` has no valid kind"))),
            }
        } else {
            Some(Tag::File)
        };
        let (Some(hex), Some(tag), Some(label), Some(path)) =
            (hex, tag, parts.next(), parts.next())
        else {
            return Err(invalid(format!(
                "entry `{line}` is not `<digest> <label> <path>`"
            )));
        };
        let digest = Digest::from_hex(hex).map_err(|e| invalid(format!("bad digest: {e}")))?;
        entries.insert(
            PathBuf::from(path),
            Record {
                label: label.to_owned(),
                digest,
                tag,
            },
        );
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Fixture {
        _tmp: tempfile::TempDir,
        ws: PathBuf,
        cas: Cas,
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let cas = Cas::open(ws.join(".anneal/cas")).unwrap();
        Fixture { _tmp: tmp, ws, cas }
    }

    fn open(f: &Fixture) -> MaterializeStore {
        MaterializeStore::open(f.ws.join(".anneal/local"), &f.ws).unwrap()
    }

    fn writable(path: &Path) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn apply_writes_readonly_records_and_is_idempotent() {
        let f = fixture();
        let digest = f.cas.put(b"{\"port\":8080}").unwrap();
        let files = vec![(PathBuf::from("config.json"), digest)];

        let mut store = open(&f);
        let report = store.apply("//:config", &files, &f.cas, false).unwrap();
        assert_eq!(report.written, vec![PathBuf::from("config.json")]);
        assert!(report.refused.is_empty());

        let dest = f.ws.join("config.json");
        assert_eq!(fs::read(&dest).unwrap(), b"{\"port\":8080}");
        let mode = fs::metadata(&dest).unwrap().permissions().mode();
        assert_eq!(mode & 0o222, 0, "materialized file is read-only");

        // Identical content: untouched, reported unchanged.
        let report = store.apply("//:config", &files, &f.cas, false).unwrap();
        assert_eq!(report.unchanged, vec![PathBuf::from("config.json")]);
        assert!(report.written.is_empty());

        // Manifest round-trips through reopen.
        let reopened = open(&f);
        assert_eq!(reopened.entries(), store.entries());
        assert!(reopened.paths().contains(Path::new("config.json")));
    }

    #[test]
    fn apply_rewrites_own_file_on_new_digest() {
        let f = fixture();
        let v1 = f.cas.put(b"v1").unwrap();
        let v2 = f.cas.put(b"v2").unwrap();
        let mut store = open(&f);
        store
            .apply(
                "//:config",
                &[(PathBuf::from("config.json"), v1)],
                &f.cas,
                false,
            )
            .unwrap();
        let report = store
            .apply(
                "//:config",
                &[(PathBuf::from("config.json"), v2)],
                &f.cas,
                false,
            )
            .unwrap();
        assert_eq!(report.written, vec![PathBuf::from("config.json")]);
        assert_eq!(fs::read(f.ws.join("config.json")).unwrap(), b"v2");
    }

    #[test]
    fn apply_refuses_user_edit_unless_forced() {
        let f = fixture();
        let v1 = f.cas.put(b"v1").unwrap();
        let v2 = f.cas.put(b"v2").unwrap();
        let files_v2 = vec![(PathBuf::from("config.json"), v2)];
        let mut store = open(&f);
        store
            .apply(
                "//:config",
                &[(PathBuf::from("config.json"), v1)],
                &f.cas,
                false,
            )
            .unwrap();

        let dest = f.ws.join("config.json");
        writable(&dest);
        fs::write(&dest, b"user edit").unwrap();

        let report = store.apply("//:config", &files_v2, &f.cas, false).unwrap();
        assert_eq!(report.refused.len(), 1);
        assert_eq!(fs::read(&dest).unwrap(), b"user edit");

        let report = store.apply("//:config", &files_v2, &f.cas, true).unwrap();
        assert_eq!(report.written, vec![PathBuf::from("config.json")]);
        assert_eq!(fs::read(&dest).unwrap(), b"v2");
    }

    #[test]
    fn apply_refuses_foreign_file_but_adopts_identical_content() {
        let f = fixture();
        let digest = f.cas.put(b"content").unwrap();
        let files = vec![(PathBuf::from("config.json"), digest)];

        // Pre-existing file with different content, never written by anneal.
        fs::write(f.ws.join("config.json"), b"theirs").unwrap();
        let mut store = open(&f);
        let report = store.apply("//:config", &files, &f.cas, false).unwrap();
        assert_eq!(report.refused.len(), 1);
        assert!(store.entries().is_empty());

        // Pre-existing file with identical content: adopted, not rewritten.
        fs::write(f.ws.join("config.json"), b"content").unwrap();
        let report = store.apply("//:config", &files, &f.cas, false).unwrap();
        assert_eq!(report.unchanged, vec![PathBuf::from("config.json")]);
        assert_eq!(store.entries().len(), 1);
    }

    #[test]
    fn apply_prunes_orphans_with_digest_guard() {
        let f = fixture();
        let a = f.cas.put(b"a").unwrap();
        let b = f.cas.put(b"b").unwrap();
        let mut store = open(&f);
        store
            .apply("//:config", &[(PathBuf::from("a.json"), a)], &f.cas, false)
            .unwrap();

        // The target now provides b.json instead: a.json is pruned.
        let report = store
            .apply("//:config", &[(PathBuf::from("b.json"), b)], &f.cas, false)
            .unwrap();
        assert_eq!(report.pruned, vec![PathBuf::from("a.json")]);
        assert!(!f.ws.join("a.json").exists());
        assert_eq!(store.paths().len(), 1);

        // An edited orphan is left in place (and stays in the manifest).
        let dest = f.ws.join("b.json");
        writable(&dest);
        fs::write(&dest, b"edited").unwrap();
        let report = store.apply("//:config", &[], &f.cas, false).unwrap();
        assert_eq!(report.refused.len(), 1);
        assert!(dest.exists());
        assert_eq!(store.paths().len(), 1);
    }

    #[test]
    fn apply_refuses_cross_label_collision() {
        let f = fixture();
        let digest = f.cas.put(b"x").unwrap();
        let other = f.cas.put(b"y").unwrap();
        let mut store = open(&f);
        store
            .apply(
                "//:one",
                &[(PathBuf::from("out.json"), digest)],
                &f.cas,
                false,
            )
            .unwrap();
        let report = store
            .apply(
                "//:two",
                &[(PathBuf::from("out.json"), other)],
                &f.cas,
                false,
            )
            .unwrap();
        assert_eq!(report.refused.len(), 1);
        assert!(report.refused[0].reason.contains("//:one"));
    }

    #[test]
    fn clean_removes_intact_skips_edited_and_filters_by_label() {
        let f = fixture();
        let a = f.cas.put(b"a").unwrap();
        let b = f.cas.put(b"b").unwrap();
        let mut store = open(&f);
        store
            .apply("//:a", &[(PathBuf::from("a.json"), a)], &f.cas, false)
            .unwrap();
        store
            .apply("//:b", &[(PathBuf::from("b.json"), b)], &f.cas, false)
            .unwrap();

        // Label-filtered clean touches only that label's entries.
        let report = store.clean(Some("//:a"), false).unwrap();
        assert_eq!(report.removed, vec![PathBuf::from("a.json")]);
        assert!(!f.ws.join("a.json").exists());
        assert!(f.ws.join("b.json").exists());

        // An edited file survives clean (without force) and keeps its entry.
        let dest = f.ws.join("b.json");
        writable(&dest);
        fs::write(&dest, b"edited").unwrap();
        let report = store.clean(None, false).unwrap();
        assert_eq!(report.refused.len(), 1);
        assert!(dest.exists());
        assert_eq!(store.entries().len(), 1);

        let report = store.clean(None, true).unwrap();
        assert_eq!(report.removed, vec![PathBuf::from("b.json")]);
        assert!(!dest.exists());
        assert!(store.entries().is_empty());
    }

    #[test]
    fn check_reports_fresh_stale_and_orphans() {
        let f = fixture();
        let v1 = f.cas.put(b"v1").unwrap();
        let v2 = f.cas.put(b"v2").unwrap();
        let mut store = open(&f);
        store
            .apply(
                "//:config",
                &[(PathBuf::from("config.json"), v1)],
                &f.cas,
                false,
            )
            .unwrap();

        let report = store
            .check("//:config", &[(PathBuf::from("config.json"), v1)])
            .unwrap();
        assert_eq!(report.fresh, vec![PathBuf::from("config.json")]);
        assert!(report.stale.is_empty());

        // Provided digest moved on: stale. The old entry is also an orphan if
        // the destination changed.
        let report = store
            .check("//:config", &[(PathBuf::from("config.json"), v2)])
            .unwrap();
        assert_eq!(report.stale, vec![PathBuf::from("config.json")]);

        let report = store
            .check("//:config", &[(PathBuf::from("renamed.json"), v1)])
            .unwrap();
        assert_eq!(report.stale.len(), 2); // missing renamed.json + orphaned config.json
    }

    #[test]
    fn tree_state_distinguishes_intact_edited_missing() {
        let f = fixture();
        let digest = f.cas.put(b"x").unwrap();
        let mut store = open(&f);
        store
            .apply("//:t", &[(PathBuf::from("x.json"), digest)], &f.cas, false)
            .unwrap();
        let entry = &store.entries()[0];
        assert_eq!(store.tree_state(entry).unwrap(), TreeState::Intact);

        let dest = f.ws.join("x.json");
        writable(&dest);
        fs::write(&dest, b"edited").unwrap();
        assert_eq!(store.tree_state(entry).unwrap(), TreeState::Edited);

        fs::remove_file(&dest).unwrap();
        assert_eq!(store.tree_state(entry).unwrap(), TreeState::Missing);
    }

    #[test]
    fn rejects_escaping_destinations() {
        let f = fixture();
        let digest = f.cas.put(b"x").unwrap();
        let mut store = open(&f);
        for bad in ["../escape.json", "/abs.json"] {
            let err = store
                .apply("//:t", &[(PathBuf::from(bad), digest)], &f.cas, false)
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn subdirectory_destinations_create_parents() {
        let f = fixture();
        let digest = f.cas.put(b"x").unwrap();
        let mut store = open(&f);
        store
            .apply(
                "//:t",
                &[(PathBuf::from("gen/deep/x.json"), digest)],
                &f.cas,
                false,
            )
            .unwrap();
        assert_eq!(fs::read(f.ws.join("gen/deep/x.json")).unwrap(), b"x");
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn outcome_fidelity_preserves_executable_bits_and_upgrades_old_copies() {
        let f = fixture();
        let script = f.cas.put(b"#!/bin/sh\necho ok\n").unwrap();
        let data = f.cas.put(b"data").unwrap();
        let mut store = open(&f);

        // A copy written before modes were preserved: plain 0o444, v1 manifest.
        store
            .apply(
                "//:t",
                &[(PathBuf::from("ci/run.sh"), script)],
                &f.cas,
                false,
            )
            .unwrap();
        assert_eq!(mode(&f.ws.join("ci/run.sh")), 0o444);
        let manifest = f.ws.join(".anneal/local/materialized");
        assert!(fs::read_to_string(&manifest)
            .unwrap()
            .starts_with("anneal-materialized v1\n"));

        let entries = vec![
            Generated::file(PathBuf::from("ci/run.sh"), script, true),
            Generated::file(PathBuf::from("data.txt"), data, false),
        ];
        // The old copy is stale only by mode.
        let report = store.check_entries("//:t", &entries).unwrap();
        assert_eq!(
            report.stale,
            vec![PathBuf::from("ci/run.sh"), PathBuf::from("data.txt")]
        );

        let mtime = fs::metadata(f.ws.join("ci/run.sh"))
            .unwrap()
            .modified()
            .unwrap();
        let report = store
            .apply_entries("//:t", &entries, &f.cas, false)
            .unwrap();
        assert!(report.refused.is_empty(), "{:?}", report.refused);
        assert_eq!(mode(&f.ws.join("ci/run.sh")), 0o555);
        assert_eq!(mode(&f.ws.join("data.txt")), 0o444);
        // A mode-only fix keeps the mtime (no spurious native rebuild).
        assert_eq!(
            fs::metadata(f.ws.join("ci/run.sh"))
                .unwrap()
                .modified()
                .unwrap(),
            mtime
        );
        assert!(fs::read_to_string(&manifest)
            .unwrap()
            .starts_with("anneal-materialized v2\n"));
        let reopened = open(&f);
        assert_eq!(reopened.entries(), store.entries());
        assert_eq!(reopened.entries()[0].tag, Tag::Executable);
        let report = reopened.check_entries("//:t", &entries).unwrap();
        assert!(report.stale.is_empty());
        let report = store
            .apply_entries("//:t", &entries, &f.cas, false)
            .unwrap();
        assert_eq!(report.unchanged.len(), 2);
    }

    #[test]
    fn outcome_fidelity_symlinks_round_trip_check_and_clean() {
        let f = fixture();
        let pm = f.cas.put(b"pm").unwrap();
        let entries = vec![
            Generated::file(PathBuf::from("fx/pm"), pm, true),
            Generated::symlink(PathBuf::from("fx/pmlink"), "./pm".into()),
            Generated::symlink(PathBuf::from("fx/other-dir/pm"), "../pm".into()),
            Generated::symlink(PathBuf::from("fx/another-dir/pm"), "../other-dir/pm".into()),
        ];
        let mut store = open(&f);
        let report = store
            .apply_entries("//:t", &entries, &f.cas, false)
            .unwrap();
        assert!(report.refused.is_empty(), "{:?}", report.refused);
        assert_eq!(report.written.len(), 4);
        assert_eq!(
            fs::read_link(f.ws.join("fx/another-dir/pm")).unwrap(),
            Path::new("../other-dir/pm")
        );
        assert_eq!(fs::read(f.ws.join("fx/another-dir/pm")).unwrap(), b"pm");
        assert!(store
            .check_entries("//:t", &entries)
            .unwrap()
            .stale
            .is_empty());
        assert_eq!(
            store
                .apply_entries("//:t", &entries, &f.cas, false)
                .unwrap()
                .unchanged
                .len(),
            4
        );

        // A user retargeting a link is an edit, never followed.
        let link = f.ws.join("fx/pmlink");
        fs::remove_file(&link).unwrap();
        let outside = f._tmp.path().join("outside");
        fs::write(&outside, b"untouched").unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let entry = store
            .entries()
            .into_iter()
            .find(|e| e.path == Path::new("fx/pmlink"))
            .unwrap();
        assert_eq!(entry.tag, Tag::Symlink);
        assert_eq!(store.tree_state(&entry).unwrap(), TreeState::Edited);
        let report = store
            .apply_entries("//:t", &entries, &f.cas, false)
            .unwrap();
        assert_eq!(report.refused.len(), 1);
        assert_eq!(fs::read_link(&link).unwrap(), outside);

        // Clean removes the intact links themselves (never their targets) and
        // keeps the edited one.
        let report = store.clean(Some("//:t"), false).unwrap();
        assert_eq!(report.removed.len(), 3);
        assert_eq!(report.refused.len(), 1);
        assert!(fs::symlink_metadata(&link).is_ok());
        assert!(!f.ws.join("fx/pm").exists());
        assert_eq!(fs::read(outside).unwrap(), b"untouched");
    }

    #[test]
    fn outcome_fidelity_never_writes_through_symlinks() {
        let f = fixture();
        let outside = f._tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let x = f.cas.put(b"x").unwrap();
        let mut store = open(&f);

        // An existing symlinked parent (user-created) is refused, not followed.
        std::os::unix::fs::symlink(&outside, f.ws.join("gen")).unwrap();
        let report = store
            .apply_entries(
                "//:t",
                &[Generated::file("gen/x".into(), x, false)],
                &f.cas,
                false,
            )
            .unwrap();
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(report.refused[0].reason.contains("symlink"));
        let report = store
            .apply_entries(
                "//:t",
                &[Generated::file("gen/x".into(), x, false)],
                &f.cas,
                true,
            )
            .unwrap();
        assert_eq!(
            report.refused.len(),
            1,
            "--force never writes through a link"
        );
        assert!(!outside.join("x").exists());

        // A forced overwrite of a foreign symlink destination replaces the link.
        std::os::unix::fs::symlink(outside.join("victim"), f.ws.join("dest")).unwrap();
        fs::write(outside.join("victim"), b"keep").unwrap();
        let report = store
            .apply_entries(
                "//:t",
                &[Generated::file("dest".into(), x, false)],
                &f.cas,
                false,
            )
            .unwrap();
        assert_eq!(report.refused.len(), 1);
        store
            .apply_entries(
                "//:t",
                &[Generated::file("dest".into(), x, false)],
                &f.cas,
                true,
            )
            .unwrap();
        assert!(fs::symlink_metadata(f.ws.join("dest")).unwrap().is_file());
        assert_eq!(fs::read(outside.join("victim")).unwrap(), b"keep");

        // One plan may not put an entry below one of its own links.
        let err = store
            .apply_entries(
                "//:t",
                &[
                    Generated::symlink("lib".into(), "sub".into()),
                    Generated::file("lib/x".into(), x, false),
                ],
                &f.cas,
                false,
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // The store's own backstop rejects unsafe link text.
        for (path, target) in [
            ("a/abs", "/etc/hosts"),
            ("a/esc", "../../x"),
            ("meta", ".git/config"),
            ("a/meta", "../.anneal/cas"),
            ("empty", ""),
        ] {
            let err = store
                .apply_entries(
                    "//:t",
                    &[Generated::symlink(path.into(), target.into())],
                    &f.cas,
                    false,
                )
                .unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "{path} -> {target}"
            );
        }
        // A forged link digest is rejected.
        let forged = Generated {
            path: "f".into(),
            digest: x,
            kind: EntryKind::Symlink("x".into()),
        };
        assert!(store
            .apply_entries("//:t", &[forged], &f.cas, false)
            .is_err());
    }

    #[test]
    fn outcome_fidelity_link_replaces_pruned_file_and_back() {
        let f = fixture();
        let x = f.cas.put(b"x").unwrap();
        let mut store = open(&f);
        let v1 = vec![
            Generated::file("shared/x".into(), x, false),
            Generated::file("lib".into(), x, false),
        ];
        store.apply_entries("//:t", &v1, &f.cas, false).unwrap();
        // Upstream turned `lib` into a link: the old file is ours, so it is
        // replaced; then back again.
        let v2 = vec![
            Generated::file("shared/x".into(), x, false),
            Generated::symlink("lib".into(), "shared".into()),
        ];
        let report = store.apply_entries("//:t", &v2, &f.cas, false).unwrap();
        assert!(report.refused.is_empty(), "{report:?}");
        assert_eq!(
            fs::read_link(f.ws.join("lib")).unwrap(),
            Path::new("shared")
        );
        let report = store.apply_entries("//:t", &v1, &f.cas, false).unwrap();
        assert!(report.refused.is_empty(), "{report:?}");
        assert!(fs::symlink_metadata(f.ws.join("lib")).unwrap().is_file());
    }
}
