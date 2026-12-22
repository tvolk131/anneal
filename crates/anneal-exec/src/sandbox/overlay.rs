//! Sealed Linux mount planning: read-only input binds, immutable directory
//! views and the experimental writable-tree overlay.
//!
//! The planner is pure so its decisions are testable on every platform; the
//! Linux backend in `sandbox.rs` turns a [`Plan`] into bubblewrap arguments.
//!
//! ## Contract
//!
//! * **Default: one read-only bind per input.** Every directory of the work
//!   tree stays writable, so tools may create undeclared scratch files next to
//!   their inputs, while each input refuses writes (`EROFS`) and unlink or
//!   rename (`EBUSY`). This is exact but costs one mount per input, and
//!   bubblewrap's per-mount cost grows with the mount count.
//! * **Past bubblewrap's 9,000-argument cap** (about 2,950 read-only inputs),
//!   per-file binds cannot launch at all. The planner then degrades in two
//!   steps, and only as far as needed to fit:
//!   1. *Groups*: a maximal subdirectory that holds no declared write, state
//!      path or separate mount becomes one read-only bind.
//!   2. *Immutable views*: a directory whose declared writes are all nested in
//!      subdirectories becomes one read-only bind, and each subdirectory on the
//!      way to a declared write is bound writable again on top of it.
//!
//!   Both make undeclared new entries in the affected directory fail with
//!   `EROFS`. They apply only to actions that could not run with per-file
//!   binds. Declared outputs, state paths, writable inputs, `HOME` and
//!   `TMPDIR` stay writable, including create, replace and rename.
//! * **Irreducible**: more read-only inputs than fit directly in one directory
//!   that also directly holds a declared write. That directory must stay
//!   writable for the write and each input needs its own bind, so the action
//!   fails before launch with `TooManyReadOnlyMounts`.
//! * **Keyed opt-in** ([`GROUP_INPUTS_ENV`] `=1` in the action's own `env`)
//!   applies step 1 at any size. It trades undeclared scratch writes inside
//!   input-only directories for a launch cost independent of the input count.
//!
//! The planner never makes a read-only input writable and never mounts a
//! store path writable.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// bubblewrap refuses more than this many arguments, including those read
/// through `--args FD`.
pub(crate) const BWRAP_MAX_ARGS: usize = 9000;

/// Each bind costs three arguments: the flag, source and destination.
const ARGS_PER_BIND: usize = 3;

/// Action `env` opt-in: group read-only input-only directories at any size.
/// It is part of the action key, so the choice is never ambient.
pub(crate) const GROUP_INPUTS_ENV: &str = "ANNEAL_LINUX_GROUP_READ_ONLY_INPUTS";

/// Action `env` opt-in (experimental): stage eligible writable trees as a
/// per-launch temporary overlay instead of a private copy.
pub(crate) const WRITABLE_OVERLAY_ENV: &str = "ANNEAL_LINUX_WRITABLE_TREE_OVERLAY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    ReadOnly,
    Writable,
}

/// One bind of `cwd/path` onto the guest's `cwd/path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Bind {
    pub path: PathBuf,
    pub access: Access,
}

/// What the planner needs to know about an action, relative to its cwd.
#[derive(Debug, Default)]
pub(crate) struct Request<'a> {
    /// Read-only inputs materialized in the work tree.
    pub read_only: Vec<&'a Path>,
    /// Declared writes: outputs, state paths and writable inputs. The parent
    /// of each must stay writable so it can be created, replaced or renamed.
    pub writes: Vec<&'a Path>,
    /// Paths mounted separately after these binds (tree mounts).
    pub mounts: Vec<&'a Path>,
    /// Arguments used by everything except these binds.
    pub other_args: usize,
    /// Keyed opt-in: group input-only directories even when per-file binds fit.
    pub group: bool,
}

/// Why no plan fits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Overflow {
    /// The writable directory with the most read-only inputs bound one by one.
    pub directory: PathBuf,
    pub inputs: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    /// Binds in mount order: every bind precedes binds below it.
    pub binds: Vec<Bind>,
    /// Directories that must exist as real directories before launch, so
    /// bubblewrap never has to create a mount point under a read-only view.
    pub required_dirs: Vec<PathBuf>,
    /// Number of directories turned into immutable views.
    pub views: usize,
    /// Whether input-only directories were grouped.
    pub grouped: bool,
}

fn fits(other_args: usize, binds: usize) -> bool {
    other_args.saturating_add(binds.saturating_mul(ARGS_PER_BIND)) < BWRAP_MAX_ARGS
}

/// Plan the read-only binds for `request`. `usable_dir` must make sure a
/// directory (relative to cwd) exists as a real directory, creating it
/// without following a symlink, and report whether it does. Immutable views
/// are only planned over usable directories.
pub(crate) fn plan(
    request: &Request,
    usable_dir: &mut dyn FnMut(&Path) -> bool,
) -> Result<Plan, Overflow> {
    let per_file: BTreeSet<&Path> = request.read_only.iter().copied().collect();
    if !request.group && fits(request.other_args, per_file.len()) {
        return Ok(Plan {
            binds: per_file.into_iter().map(read_only).collect(),
            ..Plan::default()
        });
    }

    // Every ancestor (and the path itself) of a declared write or a separate
    // mount. A group never covers one of these.
    let protected: BTreeSet<&Path> = request
        .writes
        .iter()
        .chain(&request.mounts)
        .flat_map(|p| p.ancestors())
        .collect();
    let mut ro: BTreeSet<PathBuf> = BTreeSet::new();
    for &input in &per_file {
        let mut path = input;
        while let Some(parent) = path.parent() {
            if parent.as_os_str().is_empty() || protected.contains(parent) {
                break;
            }
            path = parent;
        }
        ro.insert(path.to_path_buf());
    }
    if fits(request.other_args, ro.len()) {
        return Ok(Plan {
            binds: ro.into_iter().map(read_only).collect(),
            grouped: true,
            ..Plan::default()
        });
    }

    // Still too many: the rest sit directly in directories on the way to a
    // declared write. Turn the fullest eligible ones into immutable views.
    let direct_writes: BTreeSet<&Path> = request
        .writes
        .iter()
        .map(|w| w.parent().unwrap_or(Path::new("")))
        .collect();
    let mut views: BTreeSet<PathBuf> = BTreeSet::new();
    let mut rw: BTreeSet<PathBuf> = BTreeSet::new();
    let mut required: BTreeSet<PathBuf> = BTreeSet::new();
    let mut rejected: BTreeSet<PathBuf> = BTreeSet::new();
    let total = |ro: &BTreeSet<PathBuf>, views: &BTreeSet<PathBuf>, rw: &BTreeSet<PathBuf>| {
        ro.len() + views.len() + rw.len()
    };
    while !fits(request.other_args, total(&ro, &views, &rw)) {
        let mut counts: BTreeMap<&Path, usize> = BTreeMap::new();
        for path in &ro {
            *counts
                .entry(path.parent().unwrap_or(Path::new("")))
                .or_default() += 1;
        }
        let candidate = counts
            .iter()
            .filter(|(dir, _)| !rejected.contains(**dir))
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(dir, _)| dir.to_path_buf());
        let Some(dir) = candidate else {
            let (directory, inputs) = counts
                .iter()
                .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
                .map(|(d, n)| (d.to_path_buf(), *n))
                .unwrap_or_default();
            return Err(Overflow { directory, inputs });
        };
        match view_of(&dir, request, &direct_writes, usable_dir) {
            Some((rebinds, mount_points)) => {
                // Inputs now covered by the view, outside every writable rebind.
                ro.retain(|p| !p.starts_with(&dir) || rebinds.iter().any(|r| p.starts_with(r)));
                // A nested view replaces an earlier writable rebind of the
                // same directory, and is never rebound writable itself.
                rw.remove(&dir);
                rw.extend(rebinds.iter().filter(|r| !views.contains(*r)).cloned());
                required.extend(rebinds);
                required.extend(mount_points);
                views.insert(dir);
            }
            None => {
                rejected.insert(dir);
            }
        }
    }

    // Path ordering is component-wise, so a directory sorts before its
    // descendants: a view precedes its rebinds, which precede the read-only
    // binds inside them. At one path, an input's read-only bind goes last, so
    // a rebind never makes a read-only input writable.
    let mut ranked: Vec<(PathBuf, u8, Access)> = views
        .iter()
        .map(|p| (p.clone(), 0, Access::ReadOnly))
        .chain(rw.into_iter().map(|p| (p, 1, Access::Writable)))
        .chain(ro.into_iter().map(|p| (p, 2, Access::ReadOnly)))
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let binds = ranked
        .into_iter()
        .map(|(path, _, access)| Bind { path, access })
        .collect();
    Ok(Plan {
        binds,
        required_dirs: required.into_iter().collect(),
        views: views.len(),
        grouped: true,
    })
}

fn read_only(path: impl Into<PathBuf>) -> Bind {
    Bind {
        path: path.into(),
        access: Access::ReadOnly,
    }
}

/// The writable rebinds and mount points an immutable view of `dir` needs, or
/// `None` if `dir` must stay writable or is not a real directory.
fn view_of(
    dir: &Path,
    request: &Request,
    direct_writes: &BTreeSet<&Path>,
    usable_dir: &mut dyn FnMut(&Path) -> bool,
) -> Option<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)> {
    // A declared write directly in `dir` must be creatable and renamable.
    if direct_writes.contains(dir) {
        return None;
    }
    // A write that *is* `dir` (or contains it) needs `dir` itself writable,
    // and a path inside a separate mount is not part of the work tree.
    if request
        .writes
        .iter()
        .chain(&request.mounts)
        .any(|p| dir.starts_with(p))
    {
        return None;
    }
    let child_of = |path: &Path| -> PathBuf {
        let rest = path.strip_prefix(dir).expect("path is below dir");
        dir.join(
            rest.components()
                .next()
                .expect("path is strictly below dir"),
        )
    };
    let rebinds: BTreeSet<PathBuf> = request
        .writes
        .iter()
        .filter(|w| w.starts_with(dir) && ***w != *dir)
        .map(|w| child_of(w))
        .collect();
    // Mount points outside the rebinds sit under the read-only view, where
    // bubblewrap cannot create them. They must exist beforehand.
    let mount_points: BTreeSet<PathBuf> = request
        .mounts
        .iter()
        .filter(|m| m.starts_with(dir) && !rebinds.iter().any(|r| m.starts_with(r)))
        .map(|m| m.to_path_buf())
        .collect();
    let all_usable = std::iter::once(dir)
        .chain(rebinds.iter().map(PathBuf::as_path))
        .chain(mount_points.iter().map(PathBuf::as_path))
        .all(usable_dir);
    all_usable.then_some((rebinds, mount_points))
}

/// Linux host helpers: real-directory checks for immutable views and the
/// experimental writable-tree overlay gate.
#[cfg(target_os = "linux")]
pub(crate) mod host {
    use std::io;
    use std::path::{Component, Path};

    use anneal_action::{Action, ArtifactKind, ExecutionMode, Input};

    /// Ensure `base/rel` is a real directory, creating missing components one
    /// at a time. Refuses symlinks and non-directories: a writable rebind of a
    /// guest-planted symlink would expose a host path.
    pub(crate) fn create_real_dir(base: &Path, rel: &Path) -> io::Result<()> {
        let mut cur = base.to_path_buf();
        for part in rel.components() {
            let Component::Normal(name) = part else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "mount point is not a normal relative path",
                ));
            };
            cur.push(name);
            match std::fs::create_dir(&cur) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    if !std::fs::symlink_metadata(&cur)?.file_type().is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("`{}` is not a real directory", cur.display()),
                        ));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The writable input mounted at `path`, if any.
    pub(crate) fn writable_input<'a>(action: &'a Action, path: &Path) -> Option<&'a Input> {
        action
            .inputs()
            .values()
            .find(|i| i.writable && i.path == path)
    }

    /// Experimental: whether staging may skip the private copy of writable
    /// tree `input` and let the sandbox mount it as an overlay with a
    /// **disk-backed** upper ([`Uppers`]). Writes and copy-ups land in a
    /// per-launch directory next to the sandbox root, removed once the child
    /// has exited; the lower is never written.
    ///
    /// The upper is deliberately not bubblewrap's `--tmp-overlay`: that
    /// upper lives on bubblewrap's own root tmpfs, which bubblewrap 0.11.2
    /// cannot size-limit (`--size` applies only to `--tmpfs`, and an
    /// `--overlay` upper must be a host path, resolved before the namespace
    /// exists). A disk upper keeps RAM bounded by the page cache, like the
    /// private copy it replaces, and uses at most as much disk.
    ///
    /// The lower must be a private tree with ordinary writable modes, not the
    /// `tree_mount` view: overlay copy-up keeps the lower's `0444` modes, so
    /// every plain write to a read-only view would fail with `EACCES`.
    ///
    /// Known gap, and why this needs the keyed opt-in: unprivileged overlayfs
    /// has no `redirect_dir`, so renaming a directory that exists in the
    /// lower fails with `EXDEV`. Copy-up of a large file costs a full copy.
    pub(crate) fn writable_tree_overlay(action: &Action, input: &Input, probe_root: &Path) -> bool {
        let env = action.env();
        if action.execution_mode() != ExecutionMode::Sealed
            || input.kind != ArtifactKind::Tree
            || !input.writable
            || input.mirror_to_tree
            || env.get(super::WRITABLE_OVERLAY_ENV).map(String::as_str) != Some("1")
        {
            return false;
        }
        // Cargo vendor packages share one read-only set mount.
        if env.contains_key("ANNEAL_CARGO_BUILD_EPOCH")
            && input.path.parent() == Some(Path::new("vendor"))
        {
            return false;
        }
        // Disposable only: no declared output, state path or other input may
        // be the tree, contain it or sit inside it.
        let overlaps = |p: &Path| p.starts_with(&input.path) || input.path.starts_with(p);
        let others = action
            .inputs()
            .values()
            .filter(|i| !std::ptr::eq(*i, input))
            .map(|i| i.path.as_path());
        if action
            .outputs()
            .values()
            .map(|p| p.as_path())
            .chain(
                action
                    .states()
                    .iter()
                    .flat_map(|s| s.paths.iter().map(|p| p.as_path())),
            )
            .chain(others)
            .any(overlaps)
        {
            return false;
        }
        overlay_supported(probe_root)
    }

    /// Whether bubblewrap can mount an overlay whose upper and work
    /// directories live in `dir`. Probed once per directory: the upper's
    /// filesystem must accept overlayfs `userxattr` uppers (ext4, xfs,
    /// btrfs, tmpfs on Linux 6.6+; not overlayfs, NFS or 9p).
    pub(crate) fn overlay_supported(dir: &Path) -> bool {
        use std::collections::BTreeMap;
        use std::path::PathBuf;
        use std::sync::{Mutex, OnceLock};

        static PROBES: OnceLock<Mutex<BTreeMap<PathBuf, bool>>> = OnceLock::new();
        let probes = PROBES.get_or_init(Default::default);
        if let Some(&known) = probes.lock().unwrap().get(dir) {
            return known;
        }
        let supported = probe_disk_overlay(dir).unwrap_or(false);
        probes.lock().unwrap().insert(dir.to_path_buf(), supported);
        supported
    }

    fn probe_disk_overlay(dir: &Path) -> io::Result<bool> {
        let mut uppers = Uppers::create_in(dir)?;
        let lower = uppers.dir.join("lower");
        std::fs::create_dir(&lower)?;
        let (upper, work) = uppers.add(&lower)?;
        let Ok(program) = super::super::bwrap_program() else {
            return Ok(false);
        };
        let output = std::process::Command::new(&program)
            .args([
                "--die-with-parent",
                "--unshare-user",
                "--uid",
                super::super::SANDBOX_UID,
                "--gid",
                super::super::SANDBOX_GID,
                "--cap-drop",
                "ALL",
                "--ro-bind",
                "/",
                "/",
                "--overlay-src",
            ])
            .arg(&lower)
            .arg("--overlay")
            .arg(&upper)
            .arg(&work)
            .args(["/tmp", "--"])
            .arg(&program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()?;
        Ok(output.status.success())
    }

    /// Per-launch disk-backed overlay uppers: one hidden directory beside the
    /// sandbox root (outside the guest's view, swept by store recovery after
    /// a crash), holding an `upper` and a `work` directory per overlay.
    /// Dropping it removes everything, including directories the guest made
    /// unreadable and the `0000` work directory overlayfs creates.
    pub(crate) struct Uppers {
        dir: std::path::PathBuf,
        count: usize,
    }

    impl Uppers {
        pub(crate) fn create_in(parent: &Path) -> io::Result<Self> {
            let dir = tempfile::Builder::new()
                .prefix(".anneal-overlay-")
                .tempdir_in(parent)?
                .keep();
            Ok(Self { dir, count: 0 })
        }

        /// A fresh `(upper, work)` pair for `lower`. The merged root takes
        /// its attributes from the upper root, so copy the lower root's mode
        /// and times: the guest sees the same root as with a private copy.
        pub(crate) fn add(
            &mut self,
            lower: &Path,
        ) -> io::Result<(std::path::PathBuf, std::path::PathBuf)> {
            let base = self.dir.join(self.count.to_string());
            self.count += 1;
            std::fs::create_dir(&base)?;
            let (upper, work) = (base.join("upper"), base.join("work"));
            std::fs::create_dir(&upper)?;
            std::fs::create_dir(&work)?;
            let meta = std::fs::metadata(lower)?;
            std::fs::set_permissions(&upper, meta.permissions())?;
            std::fs::File::open(&upper)?.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(meta.accessed()?)
                    .set_modified(meta.modified()?),
            )?;
            Ok((upper, work))
        }

        #[cfg(test)]
        pub(crate) fn path(&self) -> &Path {
            &self.dir
        }
    }

    impl Drop for Uppers {
        fn drop(&mut self) {
            let _ = anneal_store::remove_dir_all_resilient(&self.dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> &Path {
        Path::new(s)
    }

    fn names(n: usize, prefix: &str) -> Vec<PathBuf> {
        (0..n)
            .map(|i| PathBuf::from(format!("{prefix}file{i}")))
            .collect()
    }

    fn run(request: &Request) -> Result<Plan, Overflow> {
        plan(request, &mut |_| true)
    }

    fn summary(plan: &Plan) -> Vec<String> {
        plan.binds
            .iter()
            .map(|b| {
                format!(
                    "{} {}",
                    match b.access {
                        Access::ReadOnly => "ro",
                        Access::Writable => "rw",
                    },
                    b.path.display()
                )
            })
            .collect()
    }

    #[test]
    fn small_actions_keep_one_bind_per_input_and_every_directory_writable() {
        let inputs = names(2500, "src/data/");
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("out/result")],
            ..Request::default()
        };
        let plan = run(&request).unwrap();
        assert_eq!(plan.binds.len(), 2500);
        assert!(!plan.grouped);
        assert_eq!(plan.views, 0);
        assert!(plan.binds.iter().all(|b| b.access == Access::ReadOnly));
    }

    #[test]
    fn past_the_cap_input_only_directories_are_grouped() {
        let inputs = names(3200, "src/data/");
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("src/result"), p("src/private")],
            ..Request::default()
        };
        let plan = run(&request).unwrap();
        assert_eq!(summary(&plan), ["ro src/data"]);
        assert!(plan.required_dirs.is_empty());
    }

    #[test]
    fn keyed_opt_in_groups_below_the_cap_but_never_creates_views() {
        let mut inputs = names(10, "lib/");
        inputs.extend(names(10, ""));
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("out/result")],
            group: true,
            ..Request::default()
        };
        let plan = run(&request).unwrap();
        // Root-level inputs stay individual: the working directory itself is
        // never grouped, so undeclared scratch files there still work.
        assert_eq!(plan.binds.len(), 11);
        assert!(summary(&plan).contains(&"ro lib".to_owned()));
        assert_eq!(plan.views, 0);
    }

    #[test]
    fn flat_inputs_with_nested_writes_become_an_immutable_view_with_writable_rebinds() {
        let inputs = names(3200, "");
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("out/result"), p("build/gen/state")],
            mounts: vec![p("vendor/pkg")],
            ..Request::default()
        };
        let plan = run(&request).unwrap();
        assert_eq!(summary(&plan), ["ro ", "rw build", "rw out"]);
        assert_eq!(
            plan.required_dirs,
            [p("build"), p("out"), p("vendor/pkg")].map(PathBuf::from)
        );
        assert_eq!(plan.views, 1);
    }

    #[test]
    fn inputs_inside_rebound_directories_stay_individually_read_only() {
        let mut inputs = names(3200, "");
        inputs.extend(names(5, "out/"));
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("out/result")],
            ..Request::default()
        };
        let plan = run(&request).unwrap();
        let s = summary(&plan);
        assert_eq!(s[0], "ro ");
        assert_eq!(s[1], "rw out");
        assert_eq!(s.len(), 7);
        assert!(s[2..].iter().all(|b| b.starts_with("ro out/file")));
    }

    #[test]
    fn a_directory_with_a_direct_write_is_never_made_read_only() {
        let inputs = names(3200, "src/");
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("src/result")],
            ..Request::default()
        };
        assert_eq!(
            run(&request).unwrap_err(),
            Overflow {
                directory: PathBuf::from("src"),
                inputs: 3200
            }
        );
    }

    #[test]
    fn only_as_many_views_as_needed_and_unusable_directories_are_skipped() {
        let mut inputs = names(2000, "a/");
        inputs.extend(names(2000, "b/"));
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("a/w/out"), p("b/w/out")],
            ..Request::default()
        };
        // `a` is the deterministic first choice and suffices.
        let plan = run(&request).unwrap();
        assert_eq!(plan.views, 1);
        assert!(summary(&plan).starts_with(&["ro a".to_owned(), "rw a/w".to_owned()]));
        // If `a` cannot be viewed (for example, it is a symlink), use `b`.
        let plan = plan_with(&request, |d| !d.starts_with("a")).unwrap();
        assert_eq!(plan.views, 1);
        assert!(summary(&plan).contains(&"ro b".to_owned()));
        assert!(summary(&plan).contains(&"rw b/w".to_owned()));
    }

    fn plan_with(request: &Request, ok: impl Fn(&Path) -> bool) -> Result<Plan, Overflow> {
        plan(request, &mut |d| ok(d))
    }

    #[test]
    fn writes_or_mounts_that_contain_a_directory_prevent_its_view() {
        let inputs = names(3200, "t/");
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("t")],
            ..Request::default()
        };
        assert!(run(&request).is_err());
    }

    #[test]
    fn a_read_only_input_is_never_rebound_writable() {
        // A read-only tree input that contains a declared output keeps its
        // per-file behaviour: the write fails rather than the input opening up.
        let mut inputs = names(3200, "");
        inputs.push(PathBuf::from("gen"));
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("gen/out")],
            ..Request::default()
        };
        let s = summary(&run(&request).unwrap());
        assert_eq!(s, ["ro ", "rw gen", "ro gen"]);
    }

    #[test]
    fn nested_views_replace_rebinds_of_the_same_directory() {
        let mut inputs = names(3100, "");
        inputs.extend(names(3000, "a/"));
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("a/w/out")],
            ..Request::default()
        };
        let plan = run(&request).unwrap();
        assert_eq!(summary(&plan), ["ro ", "ro a", "rw a/w"]);
        assert_eq!(plan.views, 2);
    }

    #[test]
    fn other_arguments_count_against_the_cap() {
        let inputs = names(2900, "src/");
        let request = Request {
            read_only: inputs.iter().map(PathBuf::as_path).collect(),
            writes: vec![p("out/x")],
            other_args: 400,
            ..Request::default()
        };
        assert_eq!(summary(&run(&request).unwrap()), ["ro src"]);
    }
}
