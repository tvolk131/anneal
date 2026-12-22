//! The VCS seam: what changed in this working tree (§11).
//!
//! Every question of the form *"which files differ from X?"* lives here — the
//! one module that talks to git — so `affected`, `why --since`, and the focus
//! cone all share one answer to it. The graph side of those queries stays in
//! the crate root; this module only produces **changed-file sets**:
//!
//! - [`changed_since`]: files differing from a literal ref (`git diff`).
//! - [`changed_base`]: files differing from where `HEAD` diverged from a ref
//!   (`git merge-base` + diff) — the CI-safe form. Diffing against the ref
//!   *itself* silently includes the branch's *stale* distance from the target
//!   branch (a `merge-base` shape fix; the classic cone-inflation footgun).
//! - [`untracked`]: files git has never tracked and no ignore rule covers —
//!   present in the working tree, invisible to `git diff`. Including them is
//!   what closes the untracked gap without sweeping ignored build junk.
//! - [`dirty`]: the whole working-tree edit horizon (staged, unstaged,
//!   untracked) — the focus cone's input.
//!
//! Deleted files appear in every diff form (ownership resolves on the path
//! string, so a deleted file still maps to its package). Rename entries
//! contribute **both** sides: the old path's owner is affected by the removal.
//!
//! Paths are returned **workspace-root-relative**: when `root` is nested inside
//! a larger git repository, repo-root-relative paths from `git diff` and
//! `git status` are filtered to the workspace prefix (`git rev-parse
//! --show-prefix`) and stripped to be workspace-relative. Changes outside the
//! workspace directory are ignored.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A failed git invocation: the command's stderr, or why it could not run.
#[derive(Debug)]
pub struct ChangesError(pub String);

impl std::fmt::Display for ChangesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChangesError {}

fn git(root: &Path, args: &[&str]) -> Result<String, ChangesError> {
    git_with_env(root, args, false)
}

fn git_pathspec(root: &Path, args: &[&str]) -> Result<String, ChangesError> {
    git_with_env(root, args, true)
}

fn git_with_env(
    root: &Path,
    args: &[&str],
    enable_magic_pathspecs: bool,
) -> Result<String, ChangesError> {
    let mut cmd = Command::new("git");
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(root);
    if enable_magic_pathspecs {
        cmd.env_remove("GIT_LITERAL_PATHSPECS")
            .env_remove("GIT_NOGLOB_PATHSPECS");
    }
    let out = cmd
        .output()
        .map_err(|e| ChangesError(format!("running git {args:?}: {e}")))?;
    if !out.status.success() {
        return Err(ChangesError(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    String::from_utf8(out.stdout).map_err(|_| {
        ChangesError(
            "Git returned a non-UTF-8 path, cannot determine affected targets reliably".into(),
        )
    })
}

fn paths(text: &str) -> Vec<PathBuf> {
    text.split('\0')
        .filter(|l| !l.is_empty())
        .map(PathBuf::from)
        .collect()
}

/// Relative path of `root` from the enclosing git repository root, or `None`
/// when `root` *is* the git repository root.
fn workspace_prefix(root: &Path) -> Result<Option<PathBuf>, ChangesError> {
    let raw = git(root, &["rev-parse", "--show-prefix"])?;
    let trimmed = raw.strip_suffix('\n').unwrap_or(&raw).trim_end_matches('/');
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(trimmed)))
    }
}

/// Filter repo-root-relative paths to those inside `prefix` and strip `prefix`
/// so callers always receive workspace-relative paths.
fn rebase_to_workspace(paths: Vec<PathBuf>, prefix: Option<&Path>) -> Vec<PathBuf> {
    let Some(prefix) = prefix else {
        return paths;
    };
    paths
        .into_iter()
        .filter_map(|p| p.strip_prefix(prefix).ok().map(Path::to_path_buf))
        .collect()
}

/// Whether `root` is unmistakably the root of a normal, non-overridden Git
/// working tree so `git rev-parse --show-prefix` is guaranteed to be empty.
///
/// Falls back to `false` (calling `workspace_prefix`) whenever any Git location
/// or config override environment variable is present, when `.git` is missing,
/// a symlink, or a linked-worktree `.git` file, or when `.git/config` mentions
/// `worktree`.
fn is_standard_repo_root(root: &Path) -> bool {
    const OVERRIDE_VARS: &[&str] = &[
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ];
    if OVERRIDE_VARS.iter().any(|v| std::env::var_os(v).is_some()) {
        return false;
    }
    let git_dir = root.join(".git");
    if !git_dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }
    if git_dir.join("HEAD").symlink_metadata().is_err()
        || !git_dir
            .join("objects")
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
        || !git_dir
            .join("refs")
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir())
    {
        return false;
    }
    // If a worktree-specific config file exists, let git resolve the prefix.
    match git_dir.join("config.worktree").symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return false,
    }
    let config_path = git_dir.join("config");
    let Ok(meta) = config_path.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return false;
    }
    let Ok(config) = std::fs::read_to_string(&config_path) else {
        return false;
    };
    !config_may_relocate_worktree(&config)
}

/// Conservative check for `.git/config` directives that could relocate the worktree
/// (`core.worktree`, `[include]`, or `[includeIf ...]`), without falsely triggering
/// on `extensions.worktreeConfig = true` when no `.git/config.worktree` exists.
fn config_may_relocate_worktree(config: &str) -> bool {
    for raw in config.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with('[') {
            if lower.starts_with("[include]")
                || lower.starts_with("[include ")
                || lower.starts_with("[includeif")
            {
                return true;
            }
            continue;
        }
        let key = lower
            .split_once('=')
            .map_or(lower.as_str(), |(k, _)| k)
            .trim();
        if key == "worktree" {
            return true;
        }
    }
    false
}

/// Files that differ from `git_ref` (a literal ref: branch, tag, SHA). Does
/// not include untracked files — compose with [`untracked`] when the working
/// tree's never-committed files matter.
pub fn changed_since(root: &Path, git_ref: &str) -> Result<Vec<PathBuf>, ChangesError> {
    // `--relative` filters to `root` and strips the workspace prefix in a single
    // git invocation. A rename across package boundaries invalidates both
    // packages (`--no-renames`), and NUL records preserve unusual filenames.
    Ok(paths(&git(
        root,
        &[
            "diff",
            "--relative",
            "--name-only",
            "--no-renames",
            "-z",
            "--end-of-options",
            git_ref,
            "--",
        ],
    )?))
}

/// Where `HEAD` diverged from `git_ref`, and the files changed since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedBase {
    /// The merge-base commit, as a SHA — the point the two histories share.
    pub base: String,
    /// Files changed from `base` to the working tree.
    pub files: Vec<PathBuf>,
}

/// Files changed since `HEAD` diverged from `git_ref` — the CI form. On a
/// pull-request checkout this is exactly the PR's change set, regardless of
/// how far the target branch has moved underneath it.
pub fn changed_base(root: &Path, git_ref: &str) -> Result<ChangedBase, ChangesError> {
    let base = git(root, &["merge-base", git_ref, "HEAD"])?
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if base.is_empty() {
        return Err(ChangesError(format!(
            "no common ancestor between {git_ref} and HEAD"
        )));
    }
    let files = changed_since(root, &base)?;
    Ok(ChangedBase { base, files })
}

/// Files present in the working tree that git has never tracked **and no
/// ignore rule covers** (`--exclude-standard`): a brand-new source file shows
/// up; `target/` and other ignored debris never do. Anneal's own store
/// (`.anneal/`) is filtered structurally as well — a repo that hasn't
/// gitignored it yet would otherwise flip every change query workspace-wide
/// after its first build.
pub fn untracked(root: &Path) -> Result<Vec<PathBuf>, ChangesError> {
    Ok(paths(&git(
        root,
        &["ls-files", "-z", "--others", "--exclude-standard"],
    )?)
    .into_iter()
    .filter(|p| !is_anneal_store(p))
    .collect())
}

/// Whether a path is inside anneal's store directory (`.anneal/…`).
fn is_anneal_store(path: &Path) -> bool {
    path.components()
        .next()
        .is_some_and(|c| c.as_os_str() == ".anneal")
}

/// The dirty working tree — staged, unstaged, and untracked — as
/// workspace-relative paths. The focus cone's edit horizon. Rename entries
/// (`R  old -> new`) contribute both sides: the old path's owner is affected
/// by the removal, the new path's by the addition.
pub fn dirty(root: &Path) -> Result<Vec<PathBuf>, ChangesError> {
    let text = git(
        root,
        &[
            "status",
            "--porcelain",
            "--no-renames",
            "-z",
            "--untracked-files=normal",
        ],
    )?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = if is_standard_repo_root(root) {
        None
    } else {
        workspace_prefix(root)?
    };
    Ok(
        rebase_to_workspace(parse_porcelain(&text), prefix.as_deref())
            .into_iter()
            .filter(|p| !is_anneal_store(p))
            .collect(),
    )
}

/// Like [`dirty`], but expands untracked directories to individual files in a
/// single `git status` invocation while excluding Anneal's `.anneal/` store
/// directory structurally so un-gitignored stores are never traversed.
///
/// Paths are returned sorted, deduplicated, and workspace-relative.
pub fn dirty_files(root: &Path) -> Result<Vec<PathBuf>, ChangesError> {
    let text = git_pathspec(
        root,
        &[
            "status",
            "--porcelain",
            "--no-renames",
            "-z",
            "--untracked-files=all",
            "--",
            ".",
            ":(exclude).anneal/",
        ],
    )?;
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let prefix = if is_standard_repo_root(root) {
        None
    } else {
        workspace_prefix(root)?
    };
    let mut files: Vec<PathBuf> = rebase_to_workspace(parse_porcelain(&text), prefix.as_deref())
        .into_iter()
        .filter(|p| !is_anneal_store(p) && !p.to_string_lossy().ends_with('/'))
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

/// With rename detection off, each porcelain record is XY, space, path.
fn parse_porcelain(text: &str) -> Vec<PathBuf> {
    text.split_terminator('\0')
        .filter_map(|line| line.get(3..))
        .map(PathBuf::from)
        .collect()
}

// A workspace can be nested in a checkout, and linked worktrees have a .git
// file. Treat even broken markers as grounds to require a successful lookup.
pub fn has_git_worktree(root: &Path) -> Result<bool, ChangesError> {
    if std::env::var_os("GIT_DIR").is_some() || std::env::var_os("GIT_WORK_TREE").is_some() {
        return Ok(true);
    }
    let root = root
        .canonicalize()
        .map_err(|e| ChangesError(format!("resolving {}: {e}", root.display())))?;
    for dir in root.ancestors() {
        let marker = dir.join(".git");
        match marker.symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ChangesError(format!("checking {}: {e}", marker.display()))),
        }
    }
    Ok(false)
}

/// The subset of `paths` tracked by git. Outside a checkout nothing is
/// tracked. Inside one, a failed lookup must never authorize a write.
pub fn tracked<'p>(
    root: &Path,
    paths: impl Iterator<Item = &'p Path>,
) -> Result<Vec<PathBuf>, ChangesError> {
    let mut paths = paths.peekable();
    if paths.peek().is_none() || !has_git_worktree(root)? {
        return Ok(Vec::new());
    }
    // ls-files has no --pathspec-from-file. A generated client or source
    // archive can exceed ARG_MAX, especially on macOS. Keep the argv short
    // and require a successful index lookup for every batch before returning.
    let mut batch = Vec::new();
    let mut bytes = 0;
    let mut found = BTreeSet::new();
    for path in paths {
        let cost = path.as_os_str().len() + 1 + size_of::<usize>();
        if !batch.is_empty() && bytes + cost > 64 * 1024 {
            tracked_batch(root, &batch, &mut found)?;
            batch.clear();
            bytes = 0;
        }
        batch.push(path);
        bytes += cost;
    }
    tracked_batch(root, &batch, &mut found)?;
    Ok(found.into_iter().collect())
}

fn tracked_batch(
    root: &Path,
    paths: &[&Path],
    found: &mut BTreeSet<PathBuf>,
) -> Result<(), ChangesError> {
    let out = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .args(["ls-files", "-z", "--"])
        .args(paths)
        .output()
        .map_err(|e| ChangesError(format!("running git ls-files: {e}")))?;
    if !out.status.success() {
        return Err(ChangesError(format!(
            "git ls-files failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    found.extend(
        String::from_utf8_lossy(&out.stdout)
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
    );
    Ok(())
}

/// Prove that a working copy is a regular file from HEAD with an unchanged
/// index. Compare raw bytes too: status can skip assume-unchanged files or
/// report a filtered checkout as clean. Never authorize edits on that basis.
pub fn check_committed_file(root: &Path, path: &Path, bytes: &[u8]) -> Result<(), ChangesError> {
    let name = path
        .to_str()
        .ok_or_else(|| ChangesError("non-UTF-8 path".into()))?;
    let index = git(
        root,
        &[
            "--literal-pathspecs",
            "ls-files",
            "--stage",
            "-z",
            "--",
            name,
        ],
    )?;
    let head = git(
        root,
        &["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--", name],
    )?;
    let refuse = || {
        ChangesError(format!(
            "{name} must be a clean, tracked regular file matching HEAD and the index"
        ))
    };
    let entry = head
        .strip_suffix(&format!("\t{name}\0"))
        .ok_or_else(refuse)?;
    let (mode, oid) = entry.split_once(" blob ").ok_or_else(refuse)?;
    if !matches!(mode, "100644" | "100755") || index != format!("{mode} {oid} 0\t{name}\0") {
        return Err(refuse());
    }
    let blob = Command::new("git")
        .current_dir(root)
        .args(["cat-file", "blob", oid])
        .output()
        .map_err(|e| ChangesError(format!("reading committed file {name}: {e}")))?;
    if !blob.status.success() || blob.stdout != bytes {
        return Err(refuse());
    }
    Ok(())
}

/// Whether git's ignore rules cover `path` (true = ignored). This advisory
/// check returns false outside a repository or on any git failure.
pub fn ignored(root: &Path, path: &Path) -> bool {
    Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["check-ignore", "-q", "--"])
        .arg(path)
        .current_dir(root)
        .status()
        .ok()
        .and_then(|s| s.code())
        == Some(0)
}

/// Check which of `paths` are covered by git's ignore rules in a single
/// `git check-ignore -z --stdin` subprocess.
///
/// Returns `Ok(empty)` without spawning git when `paths` is empty. Directory
/// probes may include a trailing `/` (matching `git check-ignore` conventions);
/// matching entries are returned verbatim as Git reports them.
pub fn ignored_batch<'p>(
    root: &Path,
    paths: impl IntoIterator<Item = &'p str>,
) -> Result<BTreeSet<String>, ChangesError> {
    let mut payload = Vec::new();
    for path in paths {
        if path.is_empty() || path.contains('\0') {
            continue;
        }
        payload.extend_from_slice(path.as_bytes());
        payload.push(0);
    }
    if payload.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut child = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ChangesError(format!("running git check-ignore: {e}")))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| ChangesError("missing stdin pipe for git check-ignore".into()))?;
    // Small payloads fit well within OS pipe buffers, avoiding a thread spawn.
    let output = if payload.len() <= 8192 {
        let write_res = stdin.write_all(&payload);
        drop(stdin);
        let out = child
            .wait_with_output()
            .map_err(|e| ChangesError(format!("waiting for git check-ignore: {e}")))?;
        if let Err(err) = write_res {
            if !matches!(out.status.code(), Some(0 | 1)) {
                return Err(ChangesError(format!(
                    "writing git check-ignore stdin: {err}"
                )));
            }
        }
        out
    } else {
        let writer = std::thread::spawn(move || stdin.write_all(&payload));
        let out = child
            .wait_with_output()
            .map_err(|e| ChangesError(format!("waiting for git check-ignore: {e}")))?;
        let write_res = writer
            .join()
            .map_err(|_| ChangesError("git check-ignore stdin writer panicked".into()))?;
        if let Err(err) = write_res {
            if !matches!(out.status.code(), Some(0 | 1)) {
                return Err(ChangesError(format!(
                    "writing git check-ignore stdin: {err}"
                )));
            }
        }
        out
    };
    match output.status.code() {
        Some(0 | 1) => {
            let mut matched = BTreeSet::new();
            for raw in output.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                if let Ok(path) = std::str::from_utf8(raw) {
                    matched.insert(path.to_owned());
                }
            }
            Ok(matched)
        }
        _ => Err(ChangesError(format!(
            "git check-ignore failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// Generated destinations that Git would see. A lookup error must never
/// imply that a generated file is safe to install.
pub fn unignored<'p>(
    root: &Path,
    paths: impl Iterator<Item = &'p Path>,
) -> Result<Vec<PathBuf>, ChangesError> {
    let paths: Vec<_> = paths.collect();
    if paths.is_empty() || !has_git_worktree(root)? {
        return Ok(Vec::new());
    }
    let ignored = ignored_batch(root, paths.iter().filter_map(|path| path.to_str()))?;
    Ok(paths
        .into_iter()
        .filter(|path| path.to_str().is_none_or(|path| !ignored.contains(path)))
        .map(Path::to_path_buf)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A real git repo with one commit on `main` and a diverged `feature`
    /// branch, so merge-base resolution has actual histories to work over.
    struct Repo {
        _tmp: tempfile::TempDir,
        root: PathBuf,
    }

    fn git_ok(root: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo() -> Repo {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        git_ok(&root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("base.txt"), "base\n").unwrap();
        git_ok(&root, &["add", "."]);
        git_ok(&root, &["commit", "-q", "-m", "base"]);
        Repo { _tmp: tmp, root }
    }

    #[test]
    fn changed_since_is_the_literal_diff() {
        let r = repo();
        fs::write(r.root.join("base.txt"), "edited\n").unwrap();
        fs::write(r.root.join("new.txt"), "new\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "edit"]);
        assert_eq!(
            changed_since(&r.root, "HEAD~1").unwrap(),
            vec![PathBuf::from("base.txt"), PathBuf::from("new.txt")]
        );
    }

    #[test]
    fn changed_base_resolves_the_merge_base_not_the_ref_tip() {
        // The wedge-critical property: after the target branch moves *forward*
        // past the divergence point, --base still reports only this branch's
        // changes. Diffing against the ref tip would (wrongly) include the
        // target branch's own new files as "changes".
        let r = repo();
        git_ok(&r.root, &["checkout", "-q", "-b", "feature"]);
        fs::write(r.root.join("feature.txt"), "f\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "feature work"]);
        // The target branch moves on without us.
        git_ok(&r.root, &["checkout", "-q", "main"]);
        fs::write(r.root.join("upstream.txt"), "u\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "upstream moves"]);
        git_ok(&r.root, &["checkout", "-q", "feature"]);

        let cb = changed_base(&r.root, "main").unwrap();
        assert_eq!(cb.files, vec![PathBuf::from("feature.txt")]);
        assert!(!cb.base.is_empty());
        // The literal diff, for contrast, would include upstream.txt.
        assert!(changed_since(&r.root, "main")
            .unwrap()
            .contains(&PathBuf::from("upstream.txt")));
    }

    #[test]
    fn untracked_lists_new_files_but_not_ignored_debris() {
        let r = repo();
        fs::write(r.root.join(".gitignore"), "ignored-dir/\n*.log\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "gitignore"]);
        fs::write(r.root.join("brand-new.txt"), "n\n").unwrap();
        fs::write(r.root.join("noise.log"), "n\n").unwrap();
        fs::create_dir_all(r.root.join("ignored-dir")).unwrap();
        fs::write(r.root.join("ignored-dir/x"), "n\n").unwrap();

        assert_eq!(
            untracked(&r.root).unwrap(),
            vec![PathBuf::from("brand-new.txt")],
            "untracked must include new sources and exclude ignored junk"
        );
    }

    #[test]
    fn untracked_excludes_the_anneal_store_itself() {
        // Without this, the first build (which creates `.anneal/`) would turn
        // every later change query workspace-wide in un-gitignored repos.
        let r = repo();
        fs::create_dir_all(r.root.join(".anneal/store/objects")).unwrap();
        fs::write(r.root.join(".anneal/store/objects/blob"), b"x").unwrap();
        fs::write(r.root.join("real.txt"), "r\n").unwrap();
        assert_eq!(untracked(&r.root).unwrap(), vec![PathBuf::from("real.txt")]);
    }

    #[test]
    fn dirty_covers_modified_untracked_and_renames() {
        let r = repo();
        fs::write(r.root.join("base.txt"), "edited\n").unwrap();
        fs::write(r.root.join("fresh.txt"), "fresh\n").unwrap();
        let dirty = dirty(&r.root).unwrap();
        assert!(dirty.contains(&PathBuf::from("base.txt")));
        assert!(dirty.contains(&PathBuf::from("fresh.txt")));
    }

    #[test]
    fn moves_keep_both_owners_and_git_path_characters() {
        let r = repo();
        let new = "other/file -> one\ntwo.txt";
        fs::create_dir(r.root.join("other")).unwrap();
        git_ok(&r.root, &["mv", "base.txt", new]);
        for files in [
            dirty(&r.root).unwrap(),
            changed_since(&r.root, "HEAD").unwrap(),
        ] {
            assert!(files.contains(&PathBuf::from("base.txt")), "{files:?}");
            assert!(files.contains(&PathBuf::from(new)), "{files:?}");
        }
        fs::write(r.root.join("new\nspace "), "x").unwrap();
        assert!(untracked(&r.root)
            .unwrap()
            .contains(&PathBuf::from("new\nspace ")));
    }

    #[test]
    fn tracked_filters_and_ignored_answers() {
        let r = repo();
        fs::write(r.root.join("untracked.txt"), "u\n").unwrap();
        let tracked = tracked(
            &r.root,
            [Path::new("base.txt"), Path::new("untracked.txt")].into_iter(),
        )
        .unwrap();
        assert_eq!(tracked, vec![PathBuf::from("base.txt")]);
        assert!(!ignored(&r.root, Path::new("base.txt")));
    }

    #[test]
    fn a_missing_ref_is_a_clear_error() {
        let r = repo();
        let err = changed_base(&r.root, "no-such-ref").unwrap_err();
        assert!(err.to_string().contains("no-such-ref"), "{err}");
    }

    #[test]
    fn nested_workspace_rebases_paths_and_ignores_sibling_changes() {
        let r = repo();
        let ws = r.root.join("apps/ws");
        fs::create_dir_all(ws.join("pkg")).unwrap();
        fs::create_dir_all(r.root.join("sibling")).unwrap();
        fs::write(ws.join("pkg/lib.rs"), "v1\n").unwrap();
        fs::write(r.root.join("sibling/other.txt"), "s1\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "initial nested"]);
        assert_eq!(
            tracked(&ws, std::iter::once(Path::new("pkg/lib.rs"))).unwrap(),
            vec![PathBuf::from("pkg/lib.rs")]
        );

        // Edit both a file inside the nested workspace and a sibling outside it.
        fs::write(ws.join("pkg/lib.rs"), "v2\n").unwrap();
        fs::write(r.root.join("sibling/other.txt"), "s2\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "edit both"]);

        // Also add an untracked file inside the workspace and a sibling untracked file.
        fs::write(ws.join("pkg/new.rs"), "new\n").unwrap();
        fs::write(r.root.join("sibling/untracked.txt"), "u\n").unwrap();

        assert_eq!(
            changed_since(&ws, "HEAD~1").unwrap(),
            vec![PathBuf::from("pkg/lib.rs")],
            "changed_since must strip workspace prefix and drop sibling paths"
        );
        assert_eq!(
            changed_base(&ws, "HEAD~1").unwrap().files,
            vec![PathBuf::from("pkg/lib.rs")]
        );
        assert_eq!(untracked(&ws).unwrap(), vec![PathBuf::from("pkg/new.rs")]);
        assert_eq!(
            dirty(&ws).unwrap(),
            vec![PathBuf::from("pkg/new.rs")],
            "dirty must strip workspace prefix and ignore sibling changes"
        );
    }

    #[test]
    fn large_materialization_checks_the_whole_index_and_ignore_list() {
        let r = repo();
        fs::write(r.root.join(".gitignore"), "/gen/\n").unwrap();
        let mut paths: Vec<_> = (0..16000)
            .map(|n| PathBuf::from(format!("gen/{n:05}/source path with spaces.js")))
            .collect();
        paths.push(PathBuf::from("base.txt"));
        paths.push(PathBuf::from("untracked.txt"));
        let all = || paths.iter().map(PathBuf::as_path);
        assert_eq!(
            tracked(&r.root, all()).unwrap(),
            [PathBuf::from("base.txt")]
        );
        assert_eq!(
            unignored(&r.root, all()).unwrap(),
            [PathBuf::from("base.txt"), PathBuf::from("untracked.txt")]
        );
    }

    #[test]
    fn ignored_batch_handles_files_directories_empty_and_malformed_worktrees() {
        let r = repo();
        fs::write(r.root.join(".gitignore"), "/gen/out.json\n/gen/dir/\n").unwrap();
        git_ok(&r.root, &["add", "."]);
        git_ok(&r.root, &["commit", "-q", "-m", "gitignore"]);

        assert!(ignored_batch(&r.root, std::iter::empty())
            .unwrap()
            .is_empty());

        let matched = ignored_batch(
            &r.root,
            [
                "gen/out.json",
                "gen/dir/",
                "gen/not_ignored.json",
                "base.txt",
            ],
        )
        .unwrap();
        assert!(matched.contains("gen/out.json"), "{matched:?}");
        assert!(matched.contains("gen/dir/"), "{matched:?}");
        assert!(!matched.contains("gen/not_ignored.json"), "{matched:?}");
        assert!(!matched.contains("base.txt"), "{matched:?}");

        // Malformed worktree must return Err rather than silently claiming clean.
        let broken = tempfile::tempdir().unwrap();
        fs::write(
            broken.path().join(".git"),
            "gitdir: /nonexistent/broken/gitdir\n",
        )
        .unwrap();
        assert!(dirty(broken.path()).is_err());
        assert!(changed_since(broken.path(), "HEAD").is_err());
        assert!(ignored_batch(broken.path(), ["a.txt"]).is_err());
    }

    #[test]
    fn dirty_and_changed_since_handle_deletions_and_custom_worktree_config() {
        let r = repo();
        fs::remove_file(r.root.join("base.txt")).unwrap();
        assert_eq!(dirty(&r.root).unwrap(), vec![PathBuf::from("base.txt")]);
        assert_eq!(
            changed_since(&r.root, "HEAD").unwrap(),
            vec![PathBuf::from("base.txt")]
        );
        // Clean tree fast path returns empty without errors.
        git_ok(&r.root, &["checkout", "--", "base.txt"]);
        assert!(dirty(&r.root).unwrap().is_empty());
        assert!(is_standard_repo_root(&r.root));

        // A fake empty `.git` directory inside a real repo must NOT trip the root fast path.
        let nested = r.root.join("sub");
        fs::create_dir_all(nested.join(".git")).unwrap();
        assert!(!is_standard_repo_root(&nested));
    }

    #[test]
    fn standard_repo_root_allows_worktree_config_extension_without_override_file() {
        let r = repo();
        let cfg_path = r.root.join(".git/config");
        let orig = fs::read_to_string(&cfg_path).unwrap();

        // `extensions.worktreeConfig = true` without `.git/config.worktree` is safe.
        fs::write(
            &cfg_path,
            format!("{orig}\n[extensions]\n\tworktreeConfig = true\n"),
        )
        .unwrap();
        assert!(is_standard_repo_root(&r.root));

        // Presence of `.git/config.worktree` forces conservative fallback.
        fs::write(r.root.join(".git/config.worktree"), "[core]\n").unwrap();
        assert!(!is_standard_repo_root(&r.root));
        fs::remove_file(r.root.join(".git/config.worktree")).unwrap();
        assert!(is_standard_repo_root(&r.root));

        // `[include]` or `core.worktree` forces conservative fallback.
        fs::write(&cfg_path, format!("{orig}\n[include]\n\tpath = extra\n")).unwrap();
        assert!(!is_standard_repo_root(&r.root));
        fs::write(
            &cfg_path,
            format!("{orig}\n[core]\n\tworktree = /tmp/other\n"),
        )
        .unwrap();
        assert!(!is_standard_repo_root(&r.root));
    }

    #[test]
    fn dirty_files_expands_untracked_dirs_excludes_anneal_store_and_handles_nested_workspaces() {
        let r = repo();
        assert!(dirty_files(&r.root).unwrap().is_empty());

        // Untracked nested directory expands to individual files; `.anneal/` is excluded,
        // while a nested `sub/.anneal/x.txt` file is preserved.
        fs::create_dir_all(r.root.join(".anneal/store/objects")).unwrap();
        fs::write(r.root.join(".anneal/store/objects/blob"), b"x").unwrap();
        fs::create_dir_all(r.root.join("newdir/sub")).unwrap();
        fs::write(r.root.join("newdir/sub/file.rs"), "fn f() {}\n").unwrap();
        fs::create_dir_all(r.root.join("sub/.anneal")).unwrap();
        fs::write(r.root.join("sub/.anneal/keep.txt"), "k\n").unwrap();
        fs::write(r.root.join("base.txt"), "edited\n").unwrap();

        let files = dirty_files(&r.root).unwrap();
        assert_eq!(
            files,
            vec![
                PathBuf::from("base.txt"),
                PathBuf::from("newdir/sub/file.rs"),
                PathBuf::from("sub/.anneal/keep.txt"),
            ]
        );

        // Nested workspace: sibling changes ignored, untracked nested workspace files included,
        // and nested `.anneal/` excluded.
        let ws = r.root.join("apps/ws");
        fs::create_dir_all(ws.join(".anneal/store")).unwrap();
        fs::write(ws.join(".anneal/store/obj"), b"o").unwrap();
        fs::create_dir_all(ws.join("pkg/deep")).unwrap();
        fs::write(ws.join("pkg/deep/a.rs"), "pub fn a() {}\n").unwrap();
        assert_eq!(
            dirty_files(&ws).unwrap(),
            vec![PathBuf::from("pkg/deep/a.rs")]
        );
    }
}
