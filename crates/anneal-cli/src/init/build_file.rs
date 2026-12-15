//! Select a package filename without reserving the native build directory.
use anneal_loader::{BuildFileResolution, ALT_BUILD_FILE_NAME, BUILD_FILE_NAME};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use super::{has_any_manifest, is_regular_file};

#[derive(Debug, Default)]
struct BuildCollision {
    /// Non-BUILD colliding entry in this directory whose name matches `build`
    /// case-insensitively (e.g. `build/`, `Build/`, `BUILD/`, or lowercase `build` file).
    existing_entry: Option<String>,
    /// CMake project file (`CMakeLists.txt`, `CMakePresets.json`, `CMakeUserPresets.json`).
    cmake_file: Option<&'static str>,
    /// `.gitignore` / Git ignore rules ignore `BUILD` (including case-insensitive `build`).
    gitignore_ignores_build: bool,
    /// `.gitignore` reserves a `build/` directory at this path.
    gitignore_ignores_build_dir: bool,
    /// True when a local signal in this directory (or root `.gitignore` at root)
    /// warrants emitting standalone guidance even when no starter targets are scaffolded.
    local_signal: bool,
}

impl BuildCollision {
    fn has_any(&self) -> bool {
        self.existing_entry.is_some()
            || self.cmake_file.is_some()
            || self.gitignore_ignores_build
            || self.gitignore_ignores_build_dir
    }

    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(entry) = &self.existing_entry {
            parts.push(format!("existing `{entry}`"));
        }
        if let Some(cmake) = self.cmake_file {
            parts.push(format!("CMake (`{cmake}`)"));
        }
        if self.gitignore_ignores_build {
            parts.push("`.gitignore` ignoring `BUILD`/`build`".to_owned());
        } else if self.gitignore_ignores_build_dir {
            parts.push("`.gitignore` reserving `build/`".to_owned());
        }
        parts.join(" and ")
    }
}

#[derive(Debug, Default)]
pub(super) struct DirBuildState {
    has_regular_build: bool,
    has_regular_alt: bool,
    has_exact_build_symlink: bool,
    has_exact_alt_symlink: bool,
    collision: BuildCollision,
}

impl DirBuildState {
    pub(super) fn existing(&self) -> bool {
        self.has_regular_build || self.has_regular_alt
    }

    pub(super) fn destination(&self, rel: &Path) -> (PathBuf, bool) {
        if self.has_regular_build || self.has_exact_build_symlink {
            (rel.join(BUILD_FILE_NAME), true)
        } else if self.has_regular_alt || self.collision.has_any() {
            (
                rel.join(ALT_BUILD_FILE_NAME),
                self.has_regular_alt || self.has_exact_alt_symlink,
            )
        } else {
            (rel.join(BUILD_FILE_NAME), false)
        }
    }

    pub(super) fn advise(&self, rel: &Path, starter: bool, notes: &mut Vec<String>) {
        let standard = rel.join(BUILD_FILE_NAME);
        let alternative = rel.join(ALT_BUILD_FILE_NAME);
        let (standard, alternative) = (standard.display(), alternative.display());
        if self.has_regular_build && self.has_regular_alt {
            notes.push(format!(
                "The package is ambiguous because both `{standard}` and `{alternative}` exist. Keep only one."
            ));
            return;
        }
        if self.has_regular_alt || self.has_exact_build_symlink || !self.collision.has_any() {
            return;
        }
        let reason = self.collision.summary();
        if self.has_regular_build {
            notes.push(format!(
                "With {reason}, consider renaming `{standard}` to `{alternative}` to avoid a conflict on case-insensitive filesystems."
            ));
        } else if starter || self.collision.local_signal {
            notes.push(format!(
                "With {reason}, use `{alternative}` to keep `build/` available on case-insensitive filesystems."
            ));
        }
    }
}

pub(super) fn inspect(
    root: &Path,
    rel: &Path,
    dir: &Path,
    scaffold: bool,
    in_git_repo: bool,
) -> DirBuildState {
    if !scaffold {
        let found = anneal_loader::inspect_build_file(dir).ok();
        return DirBuildState {
            has_regular_build: found == Some(BuildFileResolution::Found(BUILD_FILE_NAME)),
            has_regular_alt: found == Some(BuildFileResolution::Found(ALT_BUILD_FILE_NAME)),
            has_exact_build_symlink: dir
                .join(BUILD_FILE_NAME)
                .symlink_metadata()
                .is_ok_and(|m| m.is_symlink()),
            ..DirBuildState::default()
        };
    }
    let mut state = DirBuildState::default();
    let mut has_cmakelists = false;
    let mut has_ncl = false;
    let mut cmake_preset: Option<&'static str> = None;

    if let Ok(rd) = fs::read_dir(dir) {
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if name == OsStr::new(BUILD_FILE_NAME) {
                if ft.is_file() {
                    state.has_regular_build = true;
                } else if ft.is_dir() {
                    state.collision.existing_entry = Some("BUILD/".to_owned());
                    state.collision.local_signal = true;
                } else {
                    state.has_exact_build_symlink = true;
                }
            } else if name == OsStr::new(ALT_BUILD_FILE_NAME) {
                if ft.is_file() {
                    state.has_regular_alt = true;
                } else {
                    state.has_exact_alt_symlink = true;
                }
            } else if let Some(s) = name.to_str() {
                if s.eq_ignore_ascii_case(BUILD_FILE_NAME)
                    && state.collision.existing_entry.is_none()
                {
                    let label = if ft.is_dir() {
                        format!("{s}/")
                    } else {
                        s.to_owned()
                    };
                    state.collision.existing_entry = Some(label);
                    state.collision.local_signal = true;
                } else if ft.is_file() {
                    if s.ends_with(".ncl") {
                        has_ncl = true;
                    }
                    match s {
                        "CMakeLists.txt" => has_cmakelists = true,
                        "CMakePresets.json" if cmake_preset.is_none() => {
                            cmake_preset = Some("CMakePresets.json");
                        }
                        "CMakeUserPresets.json" if cmake_preset.is_none() => {
                            cmake_preset = Some("CMakeUserPresets.json");
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    if has_cmakelists
        && (rel.as_os_str().is_empty() || is_standalone_cmake_project(&dir.join("CMakeLists.txt")))
    {
        state.collision.cmake_file = Some("CMakeLists.txt");
        state.collision.local_signal = true;
    } else if let Some(preset) = cmake_preset {
        state.collision.cmake_file = Some(preset);
        state.collision.local_signal = true;
    }

    let (ignores_file, ignores_dir, local_ignore) = gitignore_build_conflicts(root, rel);
    state.collision.gitignore_ignores_build = ignores_file;
    state.collision.gitignore_ignores_build_dir = ignores_dir;
    state.collision.local_signal |= local_ignore;

    if !state.collision.gitignore_ignores_build
        && in_git_repo
        && (rel.as_os_str().is_empty() || has_any_manifest(dir) || has_ncl)
    {
        let std_rel = rel.join(BUILD_FILE_NAME);
        let alt_rel = rel.join(ALT_BUILD_FILE_NAME);
        if anneal_query::changes::ignored(root, &std_rel)
            && !anneal_query::changes::ignored(root, &alt_rel)
        {
            state.collision.gitignore_ignores_build = true;
            if rel.as_os_str().is_empty() {
                state.collision.local_signal = true;
            }
        }
    }

    state
}

fn is_standalone_cmake_project(path: &Path) -> bool {
    use std::io::Read;
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut text = String::new();
    let _ = file.take(64 * 1024).read_to_string(&mut text);
    for line in text.lines() {
        let code = line.split('#').next().unwrap_or("").trim();
        let lower = code.to_ascii_lowercase();
        if ["cmake_minimum_required", "project"].iter().any(|name| {
            lower
                .strip_prefix(name)
                .is_some_and(|args| args.trim_start().starts_with('('))
        }) {
            return true;
        }
    }
    false
}

/// Evaluate `.gitignore` files along the ancestor chain from `root` to `root/rel`
/// for rules matching `BUILD`/`build` or `build/` (case-insensitively, so collisions
/// on macOS/Windows are caught even when running on Linux or outside Git).
fn gitignore_build_conflicts(root: &Path, rel: &Path) -> (bool, bool, bool) {
    let ancestors: Vec<_> = rel.ancestors().collect();
    let mut ignores_file = false;
    let mut ignores_dir = false;
    let mut local_signal = false;

    for base in ancestors.into_iter().rev() {
        let gi_path = root.join(base).join(".gitignore");
        if !is_regular_file(&gi_path) {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&gi_path) else {
            continue;
        };
        let sub = rel.strip_prefix(base).expect("ancestor");
        let before = (ignores_file, ignores_dir);
        apply_gitignore_rules(&contents, sub, &mut ignores_file, &mut ignores_dir);
        if base == rel && (ignores_file || ignores_dir) && before != (ignores_file, ignores_dir) {
            local_signal = true;
        }
    }

    (ignores_file, ignores_dir, local_signal)
}

fn apply_gitignore_rules(
    contents: &str,
    sub: &Path,
    ignores_file: &mut bool,
    ignores_dir: &mut bool,
) {
    let sub_str = sub.to_string_lossy().replace('\\', "/");
    let expected_anchored = if sub_str.is_empty() {
        "build".to_owned()
    } else {
        format!("{sub_str}/build")
    };

    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches(['\r', ' ', '\t']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (negated, rest) = match line.strip_prefix('!') {
            Some(r) => (true, r),
            None => (false, line),
        };
        let (dir_only, rest) = match rest.strip_suffix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        if rest.is_empty() {
            continue;
        }
        let (anchored, pattern) = if let Some(unanchored) = rest.strip_prefix("**/") {
            (unanchored.contains('/'), unanchored)
        } else if let Some(rooted) = rest.strip_prefix('/') {
            (true, rooted)
        } else {
            (rest.contains('/'), rest)
        };

        let matched = if anchored {
            pattern.eq_ignore_ascii_case(&expected_anchored)
        } else {
            pattern.eq_ignore_ascii_case("build")
        };
        if !matched {
            continue;
        }

        if dir_only {
            *ignores_dir = !negated;
        } else {
            *ignores_file = !negated;
            *ignores_dir = !negated;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gitignore_rules_handle_case_insensitive_build_anchoring_and_negation() {
        let check = |rules: &str, sub: &str| {
            let (mut file, mut dir) = (false, false);
            apply_gitignore_rules(rules, Path::new(sub), &mut file, &mut dir);
            (file, dir)
        };
        assert_eq!(check("build\n", ""), (true, true));
        assert_eq!(check("build\n", "sub"), (true, true));
        assert_eq!(check("/build\n", ""), (true, true));
        assert_eq!(check("/build\n", "sub"), (false, false));
        assert_eq!(check("build/\n", ""), (false, true));
        assert_eq!(check("/build/\n", "sub"), (false, false));
        assert_eq!(check("docs/build/\n", ""), (false, false));
        assert_eq!(check("docs/build/\n", "docs"), (false, true));
        assert_eq!(check("**/build\n", "a/b"), (true, true));
        assert_eq!(check("build\n!BUILD\n", ""), (false, false));
        assert_eq!(check("target/\n# build\n", ""), (false, false));
    }
}
