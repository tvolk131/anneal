use super::*;
use crate::workspace::{gitignore_ignores_file, has_pinned_wheel};
// ---------------------------------------------------------------------------
// Python workspace inspection (local/offline locked uv projects)
// ---------------------------------------------------------------------------

pub(super) struct PythonCandidate {
    pub(super) target_name: String,
    pub(super) srcs: Vec<String>,
    pub(super) test: Option<Vec<String>>,
}

pub(super) fn inspect_python_dir(
    root: &Path,
    dir: &Path,
    rel: &Path,
    notes: &mut Vec<String>,
    cross_deps: &mut Vec<CrossPackageDep>,
) -> Option<PythonCandidate> {
    let loc = display_rel(rel);
    if !is_regular_file(&dir.join("uv.lock")) {
        let alt = ["poetry.lock", "Pipfile", "requirements.txt"]
            .into_iter()
            .find(|f| is_regular_file(&dir.join(f)));
        let gi_suffix = if gitignore_ignores_file(root, rel, "uv.lock") {
            " (note: `.gitignore` currently ignores `uv.lock`; unignore it after running `uv lock` so it stays tracked)"
        } else {
            ""
        };
        if let Some(found) = alt {
            notes.push(format!(
                "`{loc}` has pyproject.toml with `{found}` instead of uv.lock; python_workspace requires a locked uv project (`uv lock` — or `uv lock --offline` with a warm cache — see anneal rules python_workspace --examples){gi_suffix}"
            ));
        } else {
            notes.push(format!(
                "`{loc}` has pyproject.toml without uv.lock; python_workspace requires a locked uv project (`uv lock` — or `uv lock --offline` with a warm cache — see anneal rules python_workspace --examples){gi_suffix}"
            ));
        }
        return None;
    }

    let pyproject_text = match fs::read_to_string(dir.join("pyproject.toml")) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped pyproject.toml in `{loc}`: {e}"));
            return None;
        }
    };
    let pyproject = match pyproject_text.parse::<toml::Value>() {
        Ok(toml::Value::Table(t)) => toml::Value::Table(t),
        Ok(_) => {
            notes.push(format!(
                "skipped pyproject.toml in `{loc}`: manifest root must be a TOML table"
            ));
            return None;
        }
        Err(e) => {
            notes.push(format!(
                "skipped pyproject.toml in `{loc}`: invalid TOML ({e})"
            ));
            return None;
        }
    };

    let lock_text = match fs::read_to_string(dir.join("uv.lock")) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped uv.lock in `{loc}`: {e}"));
            return None;
        }
    };
    let lock = match lock_text.parse::<toml::Value>() {
        Ok(toml::Value::Table(t)) => toml::Value::Table(t),
        Ok(_) => {
            notes.push(format!(
                "skipped uv.lock in `{loc}`: lockfile root must be a TOML table"
            ));
            return None;
        }
        Err(e) => {
            notes.push(format!("skipped uv.lock in `{loc}`: invalid TOML ({e})"));
            return None;
        }
    };

    let packages = match lock.get("package").and_then(toml::Value::as_array) {
        Some(pkgs) if !pkgs.is_empty() => pkgs,
        _ => {
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock has no `[[package]]` entries"
            ));
            return None;
        }
    };

    let mut srcs = BTreeSet::new();
    let mut locked_names = BTreeSet::new();
    let mut sdist_only_pkgs: Vec<String> = Vec::new();
    let mut unsupported_source_pkgs: Vec<(String, String)> = Vec::new();
    let mut missing_local_wheels: Vec<String> = Vec::new();
    let mut non_wheel_paths: Vec<String> = Vec::new();
    let mut hard_skip_notes: Vec<String> = Vec::new();

    for pkg in packages {
        let pkg_name = pkg
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or("<unnamed>");
        locked_names.insert(pkg_name.to_ascii_lowercase());
        let Some(source) = pkg.get("source").and_then(toml::Value::as_table) else {
            hard_skip_notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock package `{pkg_name}` has no `source` table"
            ));
            continue;
        };

        if let Some(editable_or_virtual) = source
            .get("editable")
            .or_else(|| source.get("virtual"))
            .and_then(toml::Value::as_str)
        {
            let Some(norm) = normalize_package_rel_path(editable_or_virtual) else {
                cross_deps.push(CrossPackageDep {
                    ecosystem: "python",
                    from_dir: rel.to_path_buf(),
                    to_path: editable_or_virtual.to_owned(),
                    detail: format!(
                        "`{loc}/uv.lock` references editable/virtual package `{pkg_name}` at `{editable_or_virtual}` outside the package directory"
                    ),
                });
                hard_skip_notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock workspace member `{pkg_name}` path `{editable_or_virtual}` escapes the package directory"
                ));
                continue;
            };
            if is_python_reserved(&norm) {
                hard_skip_notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock workspace member `{pkg_name}` uses reserved path `{norm}`"
                ));
                continue;
            }
            if !norm.is_empty() {
                let member_manifest = format!("{norm}/pyproject.toml");
                if !is_regular_file(&dir.join(&member_manifest)) {
                    hard_skip_notes.push(format!(
                        "skipped python_workspace in `{loc}`: uv.lock member manifest `{member_manifest}` is missing"
                    ));
                    continue;
                }
                srcs.insert(member_manifest);
            }
        } else if let Some(path_str) = source.get("path").and_then(toml::Value::as_str) {
            let Some(norm) = normalize_package_rel_path(path_str) else {
                cross_deps.push(CrossPackageDep {
                    ecosystem: "python",
                    from_dir: rel.to_path_buf(),
                    to_path: path_str.to_owned(),
                    detail: format!(
                        "`{loc}/uv.lock` references path dependency `{pkg_name}` at `{path_str}` outside the package directory"
                    ),
                });
                hard_skip_notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock path dependency `{path_str}` escapes the package directory"
                ));
                continue;
            };
            if norm.is_empty() || is_python_reserved(&norm) {
                hard_skip_notes.push(format!(
                    "skipped python_workspace in `{loc}`: uv.lock path dependency `{path_str}` uses a reserved path"
                ));
                continue;
            }
            if !norm.ends_with(".whl") {
                non_wheel_paths.push(norm);
                continue;
            }
            if !is_regular_file(&dir.join(&norm)) {
                missing_local_wheels.push(norm);
                continue;
            }
            srcs.insert(norm);
        } else if source.contains_key("registry") && has_pinned_wheel(pkg) {
            // Analysis selects the compatible platform tag. Discovery stays
            // offline and cannot guarantee a usable wheel for this Python.
            continue;
        } else if source.contains_key("registry") {
            sdist_only_pkgs.push(pkg_name.to_owned());
        } else {
            let unsupported_kind = source
                .keys()
                .next()
                .map(String::as_str)
                .unwrap_or("unknown");
            unsupported_source_pkgs.push((pkg_name.to_owned(), unsupported_kind.to_owned()));
        }
    }

    if !hard_skip_notes.is_empty()
        || !non_wheel_paths.is_empty()
        || !missing_local_wheels.is_empty()
        || !sdist_only_pkgs.is_empty()
        || !unsupported_source_pkgs.is_empty()
    {
        if let Some(first) = hard_skip_notes.into_iter().next() {
            notes.push(first);
        }
        if !non_wheel_paths.is_empty() {
            let listed = format_bounded_list(&non_wheel_paths, 4);
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock path dependency `{listed}` is not a `.whl` file (python_workspace runs uv sync with --no-build; see anneal rules python_workspace --examples)"
            ));
        }
        if !missing_local_wheels.is_empty() {
            let listed = format_bounded_list(&missing_local_wheels, 4);
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock references missing local wheel `{listed}` (commit it or wire it via `deps` routing manually; see anneal rules python_workspace --examples)"
            ));
        }
        if !sdist_only_pkgs.is_empty() {
            let listed = format_bounded_list(&sdist_only_pkgs, 5);
            let extra_git = if unsupported_source_pkgs.is_empty() {
                String::new()
            } else {
                let others: Vec<String> = unsupported_source_pkgs
                    .iter()
                    .map(|(n, k)| format!("{n} ({k})"))
                    .collect();
                format!(
                    "; also found non-wheel source(s): {}",
                    format_bounded_list(&others, 4)
                )
            };
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock package `{listed}` uses unsupported `registry` source (no SHA-256 pinned binary wheels in uv.lock; python_workspace runs uv sync with --no-build{extra_git}). Keep using the project’s own test runner or lock dependencies as pinned/local wheels for offline builds (see anneal rules python_workspace --examples)"
            ));
        } else if !unsupported_source_pkgs.is_empty() {
            let (first_pkg, first_kind) = &unsupported_source_pkgs[0];
            let extra = if unsupported_source_pkgs.len() > 1 {
                let rest: Vec<String> = unsupported_source_pkgs[1..]
                    .iter()
                    .map(|(n, k)| format!("{n} ({k})"))
                    .collect();
                format!(" (plus {})", format_bounded_list(&rest, 4))
            } else {
                String::new()
            };
            notes.push(format!(
                "skipped python_workspace in `{loc}`: uv.lock package `{first_pkg}` uses unsupported `{first_kind}` source{extra}. Keep using the project’s own test runner or lock dependencies as pinned/local wheels for offline builds (see anneal rules python_workspace --examples)"
            ));
        }
        return None;
    }

    // Include README and license files referenced by `[project]` if they exist inside the package.
    for metadata_file in extract_pyproject_metadata_files(&pyproject) {
        if let Some(norm) = normalize_package_rel_path(&metadata_file) {
            if !norm.is_empty()
                && norm != "pyproject.toml"
                && norm != "uv.lock"
                && !is_python_reserved(&norm)
                && is_regular_file(&dir.join(&norm))
            {
                srcs.insert(norm);
            }
        }
    }

    // Include pytest config files if present so sandboxed pytest runs match repo settings.
    if is_regular_file(&dir.join("pytest.ini")) {
        srcs.insert("pytest.ini".to_owned());
    }
    if is_regular_file(&dir.join("setup.cfg"))
        && fs::read_to_string(dir.join("setup.cfg"))
            .ok()
            .is_some_and(|t| t.to_ascii_lowercase().contains("[tool:pytest]"))
    {
        srcs.insert("setup.cfg".to_owned());
    }
    if is_regular_file(&dir.join("tox.ini"))
        && fs::read_to_string(dir.join("tox.ini"))
            .ok()
            .is_some_and(|t| t.to_ascii_lowercase().contains("[pytest]"))
    {
        srcs.insert("tox.ini".to_owned());
    }

    // Collect Python source files (excluding automatic inputs and reserved directories).
    let mut py_files = Vec::new();
    collect_python_sources(dir, Path::new(""), &mut py_files);
    for py_file in &py_files {
        if py_file != "pyproject.toml" && py_file != "uv.lock" && !is_python_reserved(py_file) {
            srcs.insert(py_file.clone());
        }
    }

    let test = infer_python_test_args(dir, &loc, &py_files, &pyproject, &locked_names, notes);

    let target_name = pyproject
        .get("project")
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_target_name)
        .unwrap_or_else(|| dir_fallback_name(dir, rel, "python"));

    Some(PythonCandidate {
        target_name,
        srcs: srcs.into_iter().collect(),
        test,
    })
}

fn format_bounded_list(items: &[String], max_items: usize) -> String {
    if items.len() <= max_items {
        items.join(", ")
    } else {
        format!(
            "{} (+{} more)",
            items[..max_items].join(", "),
            items.len() - max_items
        )
    }
}

fn extract_pyproject_metadata_files(pyproject: &toml::Value) -> Vec<String> {
    let mut files = Vec::new();
    let Some(project) = pyproject.get("project") else {
        return files;
    };
    if let Some(readme) = project.get("readme") {
        if let Some(s) = readme.as_str() {
            files.push(s.to_owned());
        } else if let Some(s) = readme
            .as_table()
            .and_then(|t| t.get("file"))
            .and_then(toml::Value::as_str)
        {
            files.push(s.to_owned());
        }
    }
    if let Some(lic_file) = project
        .get("license")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("file"))
        .and_then(toml::Value::as_str)
    {
        files.push(lic_file.to_owned());
    }
    if let Some(lic_files) = project.get("license-files").and_then(toml::Value::as_array) {
        for entry in lic_files.iter().filter_map(toml::Value::as_str) {
            if !entry.contains('*') && !entry.contains('?') && !entry.contains('[') {
                files.push(entry.to_owned());
            }
        }
    }
    files
}

fn is_python_reserved(rel_posix: &str) -> bool {
    let first = rel_posix.split('/').next().unwrap_or("");
    PYTHON_RESERVED_DIRS.contains(&first)
}

// Only consider ordinary files in conventional test data directories.
// Ignore dotfiles, caches, symlinks and arbitrary files elsewhere.
fn python_fixture(dir: &Path, name: &str) -> bool {
    let mut parts = dir.iter().filter_map(|s| s.to_str());
    matches!(parts.next(), Some("test" | "tests"))
        && matches!(parts.next(), Some("res" | "fixtures"))
        && !name.starts_with('.')
        && !name.chars().any(char::is_control)
        && matches!(
            Path::new(name).extension().and_then(|s| s.to_str()),
            None | Some("html" | "xml" | "txt" | "csv" | "json" | "zip" | "jinja" | "jinja2")
        )
}

fn collect_python_sources(root: &Path, rel: &Path, out: &mut Vec<String>) {
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    let mut files = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let Some(s) = name.to_str() else {
            continue;
        };
        if ft.is_dir() {
            if is_init_skipped_dir(s) || PYTHON_RESERVED_DIRS.contains(&s) {
                continue;
            }
            let child_rel = if rel.as_os_str().is_empty() {
                PathBuf::from(s)
            } else {
                rel.join(s)
            };
            if is_regular_file(&root.join(&child_rel).join("anneal.toml")) {
                continue;
            }
            subdirs.push(child_rel);
        } else if ft.is_file()
            && (s.ends_with(".py")
                || s.ends_with(".pyi")
                || s == "py.typed"
                || python_fixture(rel, s))
        {
            let file_rel = if rel.as_os_str().is_empty() {
                s.to_owned()
            } else {
                format!("{}/{s}", display_rel(rel))
            };
            files.push(file_rel);
        }
    }
    files.sort();
    out.extend(files);
    subdirs.sort();
    for sub in subdirs {
        collect_python_sources(root, &sub, out);
    }
}

fn infer_python_test_args(
    dir: &Path,
    loc: &str,
    py_files: &[String],
    pyproject: &toml::Value,
    locked_names: &BTreeSet<String>,
    notes: &mut Vec<String>,
) -> Option<Vec<String>> {
    let has_pytest_locked = locked_names.contains("pytest");
    let custom_testpaths: Vec<String> = pyproject
        .get("tool")
        .and_then(|t| t.get("pytest"))
        .and_then(|p| p.get("ini_options").or(Some(p)))
        .and_then(|t| t.get("testpaths"))
        .map(|raw| match raw {
            toml::Value::String(s) => s
                .split_whitespace()
                .filter_map(normalize_package_rel_path)
                .collect(),
            toml::Value::Array(arr) => arr
                .iter()
                .filter_map(toml::Value::as_str)
                .filter_map(normalize_package_rel_path)
                .collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default();

    let mut root_tests = Vec::new();
    let mut tests_dir_tests = Vec::new();
    let mut test_dir_tests = Vec::new();
    let mut other_pytest_tests = Vec::new();

    for file in py_files {
        let file_name = file.rsplit('/').next().unwrap_or(file);
        let is_test_name = file_name.ends_with(".py")
            && (file_name.starts_with("test_")
                || (has_pytest_locked && file_name.ends_with("_test.py")));
        if !is_test_name {
            continue;
        }
        if !file.contains('/') {
            root_tests.push(file.as_str());
        } else if file.starts_with("tests/") {
            tests_dir_tests.push(file.as_str());
        } else if file.starts_with("test/") {
            test_dir_tests.push(file.as_str());
        } else if has_pytest_locked
            && (file.starts_with("testing/")
                || file.contains("/testing/")
                || file.contains("/tests/")
                || file.contains("/test/")
                || custom_testpaths
                    .iter()
                    .any(|tp| file.starts_with(&format!("{tp}/"))))
        {
            other_pytest_tests.push(file.as_str());
        }
    }

    if root_tests.is_empty()
        && tests_dir_tests.is_empty()
        && test_dir_tests.is_empty()
        && other_pytest_tests.is_empty()
    {
        return None;
    }

    let mut uses_pytest = pyproject
        .get("tool")
        .and_then(|t| t.get("pytest"))
        .is_some()
        || is_regular_file(&dir.join("pytest.ini"));
    let mut uses_unittest = false;

    for rel_file in root_tests
        .iter()
        .chain(tests_dir_tests.iter())
        .chain(test_dir_tests.iter())
        .chain(other_pytest_tests.iter())
    {
        if let Ok(text) = fs::read_to_string(dir.join(rel_file)) {
            for line in text.lines() {
                if line_imports_module(line, "pytest") {
                    uses_pytest = true;
                }
                if line_imports_module(line, "unittest") {
                    uses_unittest = true;
                }
            }
        }
    }

    if uses_pytest && !has_pytest_locked {
        notes.push(format!(
            "`{loc}` tests appear to use pytest, which is not locked offline in uv.lock; omitted `test` attribute (configure `test = [...]` once a runner is locked)"
        ));
        return None;
    }

    if has_pytest_locked {
        return Some(vec!["-m".into(), "pytest".into(), "-q".into()]);
    }
    if !uses_unittest {
        return None;
    }

    if !root_tests.is_empty() {
        Some(vec![
            "-m".to_owned(),
            "unittest".to_owned(),
            "discover".to_owned(),
        ])
    } else if !tests_dir_tests.is_empty() {
        Some(vec![
            "-m".to_owned(),
            "unittest".to_owned(),
            "discover".to_owned(),
            "-s".to_owned(),
            "tests".to_owned(),
        ])
    } else {
        Some(vec![
            "-m".to_owned(),
            "unittest".to_owned(),
            "discover".to_owned(),
            "-s".to_owned(),
            "test".to_owned(),
        ])
    }
}

fn line_imports_module(line: &str, module: &str) -> bool {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("from ") {
        let head = rest.split_whitespace().next().unwrap_or("");
        return head == module || head.starts_with(&format!("{module}."));
    }
    if let Some(rest) = trimmed.strip_prefix("import ") {
        let before_comment = rest.split('#').next().unwrap_or(rest);
        return before_comment.split(',').any(|item| {
            let head = item.split_whitespace().next().unwrap_or("");
            head == module || head.starts_with(&format!("{module}."))
        });
    }
    false
}

pub(super) fn render_python_stanza(name: &str, srcs: &[String], test: Option<&[String]>) -> String {
    let mut out = format!("python_workspace(\n    name = {},\n", starlark_str(name));
    if srcs.is_empty() {
        out.push_str("    srcs = [],\n");
    } else {
        out.push_str("    srcs = [\n");
        for src in srcs {
            out.push_str(&format!("        {},\n", starlark_str(src)));
        }
        out.push_str("    ],\n");
    }
    if let Some(args) = test {
        let fixtures: Vec<_> = srcs
            .iter()
            .filter(|src| {
                src.rsplit_once('/')
                    .is_some_and(|(dir, file)| python_fixture(Path::new(dir), file))
            })
            .map(|src| starlark_str(src))
            .collect();
        if !fixtures.is_empty() {
            out.push_str(&format!(
                "    writable_test_srcs = [{}],\n",
                fixtures.join(", ")
            ));
        }
        let rendered: Vec<String> = args.iter().map(|a| starlark_str(a)).collect();
        out.push_str(&format!("    test = [{}],\n", rendered.join(", ")));
    }
    out.push_str(")\n");
    out
}
