//! Centralized resolution of package build files (`BUILD` and `BUILD.anneal`).
//!
//! Anneal uses `BUILD` by default and accepts `BUILD.anneal` as a collision-free
//! alternative (for example, in CMake repositories where `build/` collides with
//! `BUILD` on case-insensitive filesystems such as macOS).
//!
//! Directory inspection uses `read_dir` with exact entry-name matching and
//! regular-file checks (`file_type().is_file()`), avoiding filesystem writes,
//! symlink traversal, and case-insensitive false matches against `build/`
//! directories or lowercase `build` files.

use std::ffi::OsStr;
use std::io;
use std::path::Path;

use crate::LoadError;

/// Conventional package build-file name.
pub const BUILD_FILE_NAME: &str = "BUILD";

/// Collision-free alternative package build-file name.
pub const ALT_BUILD_FILE_NAME: &str = "BUILD.anneal";

/// Supported package build-file names, in conventional-first order.
pub const BUILD_FILE_NAMES: &[&str] = &[BUILD_FILE_NAME, ALT_BUILD_FILE_NAME];

/// Result of inspecting a single directory for regular package build files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildFileResolution {
    /// Neither a regular `BUILD` nor a regular `BUILD.anneal` file exists.
    None,
    /// Exactly one regular package build file exists (`"BUILD"` or `"BUILD.anneal"`).
    Found(&'static str),
    /// Both regular `BUILD` and regular `BUILD.anneal` files exist in the directory.
    Ambiguous,
}

/// Whether `name` is one of Anneal's supported package build-file names.
pub fn is_build_file_name(name: &str) -> bool {
    BUILD_FILE_NAMES.contains(&name)
}

/// Format the workspace-relative path for a package's build file (`"BUILD"`,
/// `"BUILD.anneal"`, `"pkg/BUILD"`, or `"pkg/BUILD.anneal"`).
pub fn build_file_rel_path(package: &str, file_name: &str) -> String {
    if package.is_empty() {
        file_name.to_owned()
    } else {
        format!("{package}/{file_name}")
    }
}

/// Inspect `dir` for regular `BUILD` and/or `BUILD.anneal` files without
/// writing to disk or following symlinks.
///
/// Exact on-disk entry names are compared so that on case-insensitive
/// filesystems (e.g. macOS APFS), a `build/` directory or a lowercase `build`
/// file is never misidentified as `BUILD`.
///
/// When a directory has no build file on disk but is an installed virtual package
/// (opt-in manifest inference, see [`crate::install_virtual_packages`]), this reports
/// `Found` with the name the virtual source stands in for, so package-boundary and
/// ownership callers treat it as a package. Reading the file is the loader's job:
/// the loader itself resolves on-disk files first and never reads a virtual path.
pub fn inspect_build_file(dir: &Path) -> io::Result<BuildFileResolution> {
    let on_disk = inspect_build_file_on_disk(dir)?;
    if on_disk == BuildFileResolution::None {
        if let Some(name) = crate::virtual_packages::virtual_build_file_at(dir) {
            return Ok(BuildFileResolution::Found(name));
        }
    }
    Ok(on_disk)
}

/// [`inspect_build_file`] restricted to regular files on disk (ignores virtual packages).
pub(crate) fn inspect_build_file_on_disk(dir: &Path) -> io::Result<BuildFileResolution> {
    // Most directories on an ownership walk are not packages. Avoid a
    // directory listing unless a possible declaration actually exists.
    let mut candidate = false;
    for name in BUILD_FILE_NAMES {
        match dir.join(name).symlink_metadata() {
            Ok(meta) => candidate |= meta.is_file(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut result = BuildFileResolution::None;
    if candidate {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(&matched) = BUILD_FILE_NAMES.iter().find(|&&n| name == OsStr::new(n)) else {
                continue;
            };
            if entry.file_type()?.is_file() {
                if result != BuildFileResolution::None {
                    return Ok(BuildFileResolution::Ambiguous);
                }
                result = BuildFileResolution::Found(matched);
            }
        }
    }
    Ok(result)
}

/// Resolve the unique regular build file in `<workspace_root>/<package>`,
/// rejecting missing or ambiguous dual declarations with a helpful [`LoadError`].
pub fn resolve_package_build_file(
    workspace_root: &Path,
    package: &str,
) -> Result<&'static str, LoadError> {
    let dir = workspace_root.join(package);
    match inspect_build_file_on_disk(&dir) {
        Ok(BuildFileResolution::Found(name)) => Ok(name),
        Ok(BuildFileResolution::Ambiguous) => Err(ambiguous_build_file_error(package)),
        Ok(BuildFileResolution::None) => {
            let pkg_desc = if package.is_empty() {
                format!("workspace root ({})", dir.display())
            } else {
                format!("package `{package}` ({})", dir.display())
            };
            Err(LoadError::io(format!(
                "no `{BUILD_FILE_NAME}` or `{ALT_BUILD_FILE_NAME}` file found in {pkg_desc}"
            )))
        }
        Err(e) => Err(LoadError::io(format!(
            "reading {}: {e}",
            dir.join(BUILD_FILE_NAME).display()
        ))),
    }
}

/// Build a clear diagnostic for a directory containing both `BUILD` and `BUILD.anneal`.
pub(crate) fn ambiguous_build_file_error(package: &str) -> LoadError {
    let pkg_desc = if package.is_empty() {
        "workspace root".to_owned()
    } else {
        format!("package `{package}`")
    };
    let build_rel = build_file_rel_path(package, BUILD_FILE_NAME);
    let alt_rel = build_file_rel_path(package, ALT_BUILD_FILE_NAME);
    LoadError::io(format!(
        "ambiguous package definition in {pkg_desc}: both `{build_rel}` and `{alt_rel}` exist; \
         keep only one (use `{ALT_BUILD_FILE_NAME}` when `{BUILD_FILE_NAME}` conflicts with a `build/` directory)"
    ))
}
