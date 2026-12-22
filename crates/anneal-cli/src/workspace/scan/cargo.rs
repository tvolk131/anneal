use super::*;
use crate::workspace::{cargo_uses_workspace_inheritance, gitignore_ignores_cargo_lock};
pub(super) fn compute_cargo_excludes(
    root: &Path,
    cargo: &EmittedCargo,
    planned_pkg_dirs: &[PathBuf],
) -> Vec<String> {
    let cargo_rel = &cargo.dir;
    let cargo_abs = if cargo_rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(cargo_rel)
    };
    let mut raw_excludes = BTreeSet::new();

    // 1. Nested scaffolded packages (e.g., `frontend/`, `backend/`, or excluded crates).
    for pkg in planned_pkg_dirs {
        let sub = if cargo_rel.as_os_str().is_empty() {
            pkg.as_path()
        } else if let Ok(s) = pkg.strip_prefix(cargo_rel) {
            s
        } else {
            continue;
        };
        if sub.as_os_str().is_empty() {
            continue;
        }
        if let Some(norm) = normalize_package_rel_path(&sub.to_string_lossy()) {
            if !norm.is_empty() && norm != "Cargo.toml" && norm != "Cargo.lock" {
                raw_excludes.insert(norm);
            }
        }
    }

    // 2. Concrete existing directories listed in Cargo `[workspace].exclude`.
    if cargo.is_workspace {
        for pat in &cargo.workspace_excludes {
            if pat.contains('*') || pat.starts_with('!') {
                continue;
            }
            if let Some(norm) = normalize_package_rel_path(pat) {
                if !norm.is_empty()
                    && norm != "Cargo.toml"
                    && norm != "Cargo.lock"
                    && fs::symlink_metadata(cargo_abs.join(&norm)).is_ok()
                {
                    raw_excludes.insert(norm);
                }
            }
        }
    } else {
        // 3. For single-package crates, honor `[package].exclude` directories ONLY
        //    when they hold independent nested `Cargo.toml` crate(s) (never excluding
        //    standard Cargo source/test dirs or local `path =` dependencies).
        for pat in &cargo.package_excludes {
            if pat.contains('*') || pat.starts_with('!') {
                continue;
            }
            // Cargo `[package].exclude` uses gitignore syntax where a leading `/`
            // anchors the pattern to the package root.
            let stripped = pat.strip_prefix('/').unwrap_or(pat);
            let Some(norm) = normalize_package_rel_path(stripped) else {
                continue;
            };
            if norm.is_empty() || norm == "Cargo.toml" || norm == "Cargo.lock" {
                continue;
            }
            let first_seg = norm.split('/').next().unwrap_or("");
            if matches!(first_seg, "src" | "tests" | "examples" | "benches") {
                continue;
            }
            if cargo.local_path_deps.iter().any(|dep| {
                dep == &norm
                    || dep.starts_with(&format!("{norm}/"))
                    || norm.starts_with(&format!("{dep}/"))
            }) {
                continue;
            }
            let cand_abs = cargo_abs.join(&norm);
            if cand_abs.symlink_metadata().is_ok_and(|m| m.is_dir())
                && dir_contains_cargo_manifest(&cand_abs, 3)
            {
                raw_excludes.insert(norm);
            }
        }
    }

    // Prune redundant child excludes when an ancestor directory is already excluded.
    let sorted: Vec<String> = raw_excludes.into_iter().collect();
    let mut pruned = Vec::new();
    for entry in sorted {
        let covered = pruned
            .iter()
            .any(|anc: &String| entry.starts_with(&format!("{anc}/")));
        if !covered {
            pruned.push(entry);
        }
    }
    pruned
}

fn dir_contains_cargo_manifest(dir: &Path, max_depth: usize) -> bool {
    if is_regular_file(&dir.join("Cargo.toml")) {
        return true;
    }
    if max_depth == 0 {
        return false;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut children: Vec<PathBuf> = rd
        .take(128)
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|s| !is_init_skipped_dir(s))
        })
        .map(|e| e.path())
        .collect();
    children.sort();
    children
        .into_iter()
        .any(|child| dir_contains_cargo_manifest(&child, max_depth - 1))
}

pub(super) fn render_cargo_stanza(name: &str, excludes: &[String]) -> String {
    if excludes.is_empty() {
        return format!("cargo_workspace(name = {})\n", starlark_str(name));
    }
    let mut out = format!(
        "cargo_workspace(\n    name = {},\n    exclude = [\n",
        starlark_str(name)
    );
    for ex in excludes {
        out.push_str(&format!("        {},\n", starlark_str(ex)));
    }
    out.push_str("    ],\n)\n");
    out
}

// ---------------------------------------------------------------------------
// Cargo workspace inspection
// ---------------------------------------------------------------------------

pub(super) struct CargoCandidate {
    pub(super) target_name: String,
    pub(super) is_workspace: bool,
    pub(super) workspace_excludes: Vec<String>,
    pub(super) package_excludes: Vec<String>,
    pub(super) local_path_deps: Vec<String>,
}

pub(super) enum CargoInspection {
    Emit(CargoCandidate),
    /// Manifest defines a `[workspace]` that could not be safely scaffolded;
    /// still suppress scaffolding nested member crates underneath it (respecting exclude).
    SkipOwningSubtree(Vec<String>),
    Skip,
}

pub(super) fn inspect_cargo_dir(
    root: &Path,
    dir: &Path,
    rel: &Path,
    build_rel: &Path,
    notes: &mut Vec<String>,
    cross_deps: &mut Vec<CrossPackageDep>,
) -> CargoInspection {
    let loc = display_rel(rel);
    let manifest_path = dir.join("Cargo.toml");
    let text = match fs::read_to_string(&manifest_path) {
        Ok(t) => t,
        Err(e) => {
            notes.push(format!("skipped Cargo.toml in `{loc}`: {e}"));
            return CargoInspection::Skip;
        }
    };
    let val = match text.parse::<toml::Value>() {
        Ok(toml::Value::Table(t)) => toml::Value::Table(t),
        Ok(_) => {
            notes.push(format!(
                "skipped Cargo.toml in `{loc}`: manifest root must be a TOML table"
            ));
            return CargoInspection::Skip;
        }
        Err(e) => {
            notes.push(format!("skipped Cargo.toml in `{loc}`: invalid TOML ({e})"));
            return CargoInspection::Skip;
        }
    };

    let workspace_tbl = val.get("workspace").and_then(toml::Value::as_table);
    let package_tbl = val.get("package").and_then(toml::Value::as_table);
    let package_name = package_tbl
        .and_then(|p| p.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let workspace_excludes: Vec<String> = workspace_tbl
        .and_then(|ws| ws.get("exclude"))
        .and_then(toml::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let skip_result = if workspace_tbl.is_some() {
        CargoInspection::SkipOwningSubtree(workspace_excludes.clone())
    } else {
        CargoInspection::Skip
    };

    if workspace_tbl.is_none() && package_name.is_none() {
        notes.push(format!(
            "skipped Cargo.toml in `{loc}`: missing `[package]` name or `[workspace]`"
        ));
        return skip_result;
    }

    // A `[package]` that explicitly points to an outer workspace or inherits
    // workspace fields (`*.workspace = true`) is a member, not a standalone root.
    if workspace_tbl.is_none() {
        if let Some(ws_ref) = package_tbl
            .and_then(|p| p.get("workspace"))
            .and_then(toml::Value::as_str)
        {
            notes.push(format!(
                "skipped Cargo.toml in `{loc}`: package belongs to external workspace `{ws_ref}`"
            ));
            return CargoInspection::Skip;
        }
        if cargo_uses_workspace_inheritance(&val) {
            notes.push(format!(
                "skipped Cargo.toml in `{loc}`: manifest inherits from an enclosing Cargo workspace (`workspace = true`)"
            ));
            return CargoInspection::Skip;
        }
    }

    // Virtual workspace must declare at least one member.
    if let Some(ws) = workspace_tbl {
        if package_name.is_none() {
            let member_count = ws
                .get("members")
                .and_then(toml::Value::as_array)
                .map(|arr| arr.iter().filter_map(toml::Value::as_str).count())
                .unwrap_or(0);
            if member_count == 0 {
                notes.push(format!(
                    "skipped Cargo.toml in `{loc}`: virtual `[workspace]` has no members"
                ));
                return skip_result;
            }
        }
    }

    // Ensure `[workspace].members` do not escape the package directory.
    let mut member_dirs: Vec<PathBuf> = Vec::new();
    if let Some(ws) = workspace_tbl {
        if let Some(members) = ws.get("members").and_then(toml::Value::as_array) {
            for member in members.iter().filter_map(toml::Value::as_str) {
                if path_escapes_base(Path::new(""), Path::new(member)) {
                    notes.push(format!(
                        "skipped Cargo.toml in `{loc}`: workspace member `{member}` escapes the package directory"
                    ));
                    return skip_result;
                }
                let mut prefix = dir.to_path_buf();
                for part in Path::new(member).components() {
                    prefix.push(part);
                    if prefix.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
                        notes.push(format!("skipped Cargo.toml in `{loc}`: workspace member `{member}` crosses a symlink"));
                        return skip_result;
                    }
                }
                collect_cargo_member_dirs(dir, member, &mut member_dirs);
            }
        }
    }

    // Ensure root manifest path dependencies do not escape the package directory.
    if let Some(escaping) = find_escaping_cargo_path_dep(&val, Path::new("")) {
        cross_deps.push(CrossPackageDep {
            ecosystem: "cargo",
            from_dir: rel.to_path_buf(),
            to_path: escaping.clone(),
            detail: format!(
                "`{loc}/Cargo.toml` depends on external path `{escaping}`; place a Cargo `[workspace]` at a common ancestor to model both together"
            ),
        });
        notes.push(format!(
            "skipped Cargo.toml in `{loc}`: path dependency `{escaping}` escapes the package directory"
        ));
        return skip_result;
    }

    // Ensure workspace member path dependencies stay inside this Cargo workspace root.
    for member_rel in &member_dirs {
        let member_manifest = dir.join(member_rel).join("Cargo.toml");
        if let Ok(m_text) = fs::read_to_string(&member_manifest) {
            if let Ok(m_val) = m_text.parse::<toml::Value>() {
                if let Some(escaping) = find_escaping_cargo_path_dep(&m_val, member_rel) {
                    cross_deps.push(CrossPackageDep {
                        ecosystem: "cargo",
                        from_dir: rel.join(member_rel),
                        to_path: escaping.clone(),
                        detail: format!(
                            "Cargo member `{}` in `{loc}` depends on external path `{escaping}` outside the workspace root",
                            display_rel(member_rel)
                        ),
                    });
                    notes.push(format!(
                        "skipped Cargo.toml in `{loc}`: member `{}` path dependency `{escaping}` escapes the workspace directory",
                        display_rel(member_rel)
                    ));
                    return skip_result;
                }
            }
        }
    }

    // Friendly readiness notes for Cargo's `--offline --locked` requirements.
    let has_lock = is_regular_file(&dir.join("Cargo.lock"));
    let has_vendor = dir.join("vendor").is_dir();
    if !has_lock && !has_vendor {
        notes.push(format!(
            "`{loc}` has no Cargo.lock; run `cargo generate-lockfile` before `anneal check` or `anneal build` (cargo_workspace runs with --offline --locked)"
        ));
        if gitignore_ignores_cargo_lock(root, rel) {
            notes.push(format!(
                "`{loc}` `.gitignore` currently ignores `Cargo.lock`; unignore it after running `cargo generate-lockfile` so the lockfile stays tracked for offline verification"
            ));
        }
    } else if has_lock && !has_vendor {
        if let Ok(lock_text) = fs::read_to_string(dir.join("Cargo.lock")) {
            if lock_text.contains("source = \"git+") {
                notes.push(format!(
                    "`{loc}` Cargo.lock includes Git dependencies; add `git_sources` pins in {} (see docs/cargo-git.md) or commit `vendor/`",
                    build_rel.display()
                ));
            }
        }
    }

    let package_excludes: Vec<String> = package_tbl
        .and_then(|p| p.get("exclude"))
        .and_then(toml::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let local_path_deps = collect_local_cargo_path_deps(&val);

    let target_name = match package_name {
        Some(name) => sanitize_target_name(name),
        None => dir_fallback_name(dir, rel, "workspace"),
    };
    CargoInspection::Emit(CargoCandidate {
        target_name,
        is_workspace: workspace_tbl.is_some(),
        workspace_excludes,
        package_excludes,
        local_path_deps,
    })
}

fn collect_local_cargo_path_deps(manifest: &toml::Value) -> Vec<String> {
    let mut deps = BTreeSet::new();
    let mut push_table = |tbl: &toml::map::Map<String, toml::Value>| {
        for dep_val in tbl.values() {
            if let Some(p) = dep_val.get("path").and_then(toml::Value::as_str) {
                if let Some(norm) = normalize_package_rel_path(p) {
                    if !norm.is_empty() {
                        deps.insert(norm);
                    }
                }
            }
        }
    };
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = manifest.get(section).and_then(toml::Value::as_table) {
            push_table(tbl);
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for cfg_tbl in targets.values().filter_map(toml::Value::as_table) {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(tbl) = cfg_tbl.get(section).and_then(toml::Value::as_table) {
                    push_table(tbl);
                }
            }
        }
    }
    deps.into_iter().collect()
}

fn collect_cargo_member_dirs(root: &Path, member: &str, out: &mut Vec<PathBuf>) {
    let glob_prefix = if member == "*" {
        Some("")
    } else {
        member.strip_suffix("/*")
    };
    match glob_prefix {
        Some(prefix) => {
            let base = if prefix.is_empty() {
                root.to_path_buf()
            } else {
                root.join(prefix)
            };
            if let Ok(rd) = fs::read_dir(&base) {
                let mut entries: Vec<PathBuf> = rd
                    .flatten()
                    .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                    .map(|e| {
                        let name = e.file_name();
                        if prefix.is_empty() {
                            PathBuf::from(name)
                        } else {
                            Path::new(prefix).join(name)
                        }
                    })
                    .filter(|rel| is_regular_file(&root.join(rel).join("Cargo.toml")))
                    .collect();
                entries.sort();
                out.extend(entries);
            }
        }
        None if member.contains('*') => {}
        None => {
            let rel = PathBuf::from(member);
            if is_regular_file(&root.join(&rel).join("Cargo.toml")) {
                out.push(rel);
            }
        }
    }
}

fn find_escaping_cargo_path_dep(manifest: &toml::Value, base_rel: &Path) -> Option<String> {
    let check_dep_table = |tbl: &toml::map::Map<String, toml::Value>| -> Option<String> {
        for dep_val in tbl.values() {
            if let Some(p) = dep_val.get("path").and_then(toml::Value::as_str) {
                if path_escapes_base(base_rel, Path::new(p)) {
                    return Some(p.to_owned());
                }
            }
        }
        None
    };

    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = manifest.get(section).and_then(toml::Value::as_table) {
            if let Some(p) = check_dep_table(tbl) {
                return Some(p);
            }
        }
    }
    if let Some(tbl) = manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        if let Some(p) = check_dep_table(tbl) {
            return Some(p);
        }
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for cfg_tbl in targets.values().filter_map(toml::Value::as_table) {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(tbl) = cfg_tbl.get(section).and_then(toml::Value::as_table) {
                    if let Some(p) = check_dep_table(tbl) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}
