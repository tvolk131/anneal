//! Read-only, local Cargo workspace member graph helper for advisory focused
//! test suggestions (`test:unit`, `test:bin`, `test:integration`).
//!
//! Parses explicit Cargo workspace manifests directly from disk without running
//! `cargo metadata` or any subprocess, never writes to the workspace, and never
//! narrows default verification. Unsupported or uncertain shapes yield no
//! suggestions.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anneal_core::Label;
use toml::{Table, Value};

const DEP_SECTIONS: [(&str, bool); 3] = [
    ("dependencies", false),
    ("build-dependencies", false),
    ("dev-dependencies", true),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TestKind {
    Unit,
    Bin,
    Integration,
}

#[derive(Debug, Clone)]
struct TargetSpec {
    name: String,
    rel_path: PathBuf,
}

#[derive(Debug)]
struct Member {
    name: String,
    rel: PathBuf,
    has_lib_file: bool,
    has_testable_lib: bool,
    has_main_file: bool,
    bins: Vec<TargetSpec>,
    integration_tests: Vec<TargetSpec>,
}

/// Suggest ordered, deduplicated full test selector labels for `changed` files
/// (paths relative to repo `root`) affecting a `cargo_workspace` `target`.
///
/// Direct edits rank ahead of downstream local path-dependency consumers.
/// Returns an empty list for unsupported, unsafe, or uncertain shapes.
pub fn suggest(root: &Path, target: &Label, changed: &[PathBuf]) -> Vec<String> {
    let base = target.base();
    ranked_tests(root, Path::new(target.package()), changed)
        .unwrap_or_default()
        .into_iter()
        .map(|(_, kind, member, name)| match kind {
            TestKind::Unit => format!("{base}[test:unit:{member}]"),
            TestKind::Bin => format!("{base}[test:bin:{member}:{name}]"),
            TestKind::Integration => format!("{base}[test:integration:{member}:{name}]"),
        })
        .filter(|s| Label::parse(s).is_ok())
        .collect()
}

/// Native commands share the selector ranking without inventing target labels.
pub(crate) fn native(dir: &Path, changed: &[PathBuf]) -> Vec<(Vec<String>, bool)> {
    ranked_tests(dir, Path::new(""), changed)
        .unwrap_or_default()
        .into_iter()
        .map(|(distance, kind, member, name)| {
            let mut args = vec!["-p".into(), member];
            match kind {
                TestKind::Unit => args.push("--lib".into()),
                TestKind::Bin => args.extend(["--bin".into(), name]),
                TestKind::Integration => args.extend(["--test".into(), name]),
            }
            (args, distance > 0)
        })
        .collect()
}

type RankedTest = (usize, TestKind, String, String);

fn ranked_tests(root: &Path, pkg_rel: &Path, changed: &[PathBuf]) -> Option<Vec<RankedTest>> {
    if changed.is_empty() {
        return None;
    }

    let root_canon = root.canonicalize().ok()?;
    let ws_dir = root.join(pkg_rel).canonicalize().ok()?;
    if ws_dir != join_rel(&root_canon, pkg_rel) {
        return None;
    }

    let mut ws_changed = Vec::with_capacity(changed.len());
    for raw in changed {
        let norm = normalize_safe_rel(raw)?;
        let ws_rel = strip_rel(&norm, pkg_rel)?.to_path_buf();
        if ws_rel.as_os_str().is_empty()
            || ws_rel.extension().and_then(OsStr::to_str) != Some("rs")
            || !is_safe_changed_under(&ws_dir, &ws_rel)
        {
            return None;
        }
        ws_changed.push(ws_rel);
    }

    let root_manifest = read_manifest(&ws_dir)?;
    let member_rels = collect_explicit_members(&root_manifest)?;
    if member_rels.is_empty() {
        return None;
    }

    let mut members = Vec::with_capacity(member_rels.len());
    let mut manifests = Vec::with_capacity(member_rels.len());
    let mut dir_to_idx = BTreeMap::new();
    let mut seen_names = BTreeSet::new();

    for rel in member_rels {
        let dir = join_rel(&ws_dir, &rel);
        if dir.canonicalize().ok()? != dir {
            return None;
        }
        let manifest = if rel.as_os_str().is_empty() {
            root_manifest.clone()
        } else {
            read_manifest(&dir)?
        };
        let member = parse_member(&dir, rel.clone(), &manifest)?;
        if !seen_names.insert(member.name.clone()) {
            return None;
        }
        dir_to_idx.insert(rel, members.len());
        members.push(member);
        manifests.push(manifest);
    }

    let ws_deps = collect_workspace_path_deps(&root_manifest, &ws_dir, &members, &dir_to_idx);
    let (rev_normal, rev_dev) =
        build_reverse_deps(&ws_dir, &members, &manifests, &dir_to_idx, &ws_deps);

    let mut candidates: BTreeMap<(TestKind, usize, String), usize> = BTreeMap::new();
    let mut downstream_roots = BTreeSet::new();

    for ws_rel in &ws_changed {
        let idx = find_owning_member(&members, ws_rel)?;
        let member = &members[idx];
        let member_dir = join_rel(&ws_dir, &member.rel);
        let in_member = strip_rel(ws_rel, &member.rel)?;
        if in_member.as_os_str().is_empty() || has_nested_manifest(&member_dir, in_member) {
            return None;
        }
        record_direct_targets(
            &member_dir,
            idx,
            member,
            in_member,
            &mut candidates,
            &mut downstream_roots,
        )?;
    }

    for (idx, dist) in bfs_downstream(&members, &rev_normal, &rev_dev, &downstream_roots) {
        add_all_member_targets(idx, &members[idx], dist, &mut candidates);
    }

    // Candidate keys are unique and member names were validated above.
    let mut ranked: Vec<_> = candidates
        .into_iter()
        .map(|((kind, idx, name), distance)| (distance, kind, members[idx].name.clone(), name))
        .collect();
    ranked.sort();
    Some(ranked)
}

fn collect_explicit_members(root_manifest: &Value) -> Option<Vec<PathBuf>> {
    let mut member_set = BTreeSet::new();
    if let Some(ws_val) = root_manifest.get("workspace") {
        let ws = ws_val.as_table()?;
        let mut excluded = Vec::new();
        if let Some(ex_val) = ws.get("exclude") {
            for item in ex_val.as_array()? {
                excluded.push(normalize_member_rel(item.as_str()?)?);
            }
        }
        let mut raw_members = Vec::new();
        if let Some(members_val) = ws.get("members") {
            for item in members_val.as_array()? {
                raw_members.push(normalize_member_rel(item.as_str()?)?);
            }
        } else if root_manifest.get("package").is_none() {
            return None;
        }
        if root_manifest.get("package").is_some() {
            raw_members.push(PathBuf::new());
        }
        for rel in raw_members {
            if !excluded.iter().any(|ex| is_excluded(&rel, ex)) {
                member_set.insert(rel);
            }
        }
    } else if root_manifest.get("package").is_some() {
        member_set.insert(PathBuf::new());
    } else {
        return None;
    }
    Some(member_set.into_iter().collect())
}

fn is_excluded(member: &Path, excluded: &Path) -> bool {
    if excluded.as_os_str().is_empty() {
        member.as_os_str().is_empty()
    } else {
        member.starts_with(excluded)
    }
}

fn parse_member(dir: &Path, rel: PathBuf, manifest: &Value) -> Option<Member> {
    let package = manifest.get("package")?.as_table()?;
    let name = package.get("name")?.as_str()?;
    if !is_valid_ident(name) {
        return None;
    }

    let autolib = package
        .get("autolib")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let lib_table = match manifest.get("lib") {
        None => None,
        Some(v) => Some(v.as_table()?),
    };
    let standard_lib_configured = match lib_table.and_then(|t| t.get("path")) {
        Some(path_val) => path_val
            .as_str()
            .and_then(|s| normalize_safe_rel(Path::new(s)))
            .is_some_and(|p| p == Path::new("src/lib.rs")),
        None => autolib,
    };
    let has_lib_file =
        standard_lib_configured && is_regular_file_under(dir, Path::new("src/lib.rs"));
    let has_testable_lib = has_lib_file && !is_target_disabled(lib_table);

    Some(Member {
        name: name.to_owned(),
        rel,
        has_lib_file,
        has_testable_lib,
        has_main_file: is_regular_file_under(dir, Path::new("src/main.rs")),
        bins: discover_bins(dir, name, package, manifest)?,
        integration_tests: discover_integration_tests(dir, package, manifest)?,
    })
}

fn discover_bins(
    dir: &Path,
    pkg_name: &str,
    package: &Table,
    manifest: &Value,
) -> Option<Vec<TargetSpec>> {
    let autobins = package
        .get("autobins")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut claimed_paths = BTreeSet::new();
    let mut claimed_names = BTreeSet::new();
    let mut bins = Vec::new();

    if let Some(bin_val) = manifest.get("bin") {
        for entry in bin_val.as_array()? {
            let Some(tbl) = entry.as_table() else {
                continue;
            };
            let Some(bin_name) = tbl.get("name").and_then(Value::as_str) else {
                continue;
            };
            let bin_path = match tbl.get("path").and_then(Value::as_str) {
                Some(p) => normalize_safe_rel(Path::new(p)),
                None => {
                    let default_bin = PathBuf::from(format!("src/bin/{bin_name}.rs"));
                    if !is_regular_file_under(dir, &default_bin) && bin_name == pkg_name {
                        Some(PathBuf::from("src/main.rs"))
                    } else {
                        Some(default_bin)
                    }
                }
            };
            let fresh = claimed_names.insert(bin_name.to_owned());
            if let Some(ref p) = bin_path {
                claimed_paths.insert(p.clone());
            }
            if let Some(p) = bin_path.filter(|p| {
                fresh
                    && !is_target_disabled(Some(tbl))
                    && is_valid_ident(bin_name)
                    && is_standard_bin_path(p)
                    && is_regular_file_under(dir, p)
            }) {
                bins.push(TargetSpec {
                    name: bin_name.to_owned(),
                    rel_path: p,
                });
            }
        }
    }

    if autobins {
        let main_rel = PathBuf::from("src/main.rs");
        if !claimed_paths.contains(&main_rel)
            && !claimed_names.contains(pkg_name)
            && is_regular_file_under(dir, &main_rel)
        {
            bins.push(TargetSpec {
                name: pkg_name.to_owned(),
                rel_path: main_rel,
            });
        }
        scan_rs_dir(dir, "src/bin", &claimed_paths, &claimed_names, &mut bins);
    }

    bins.sort_by(|a, b| a.name.cmp(&b.name));
    Some(bins)
}

fn discover_integration_tests(
    dir: &Path,
    package: &Table,
    manifest: &Value,
) -> Option<Vec<TargetSpec>> {
    let autotests = package
        .get("autotests")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut claimed_paths = BTreeSet::new();
    let mut claimed_names = BTreeSet::new();
    let mut tests = Vec::new();

    if let Some(test_val) = manifest.get("test") {
        for entry in test_val.as_array()? {
            let Some(tbl) = entry.as_table() else {
                continue;
            };
            let Some(test_name) = tbl.get("name").and_then(Value::as_str) else {
                continue;
            };
            let test_path = match tbl.get("path").and_then(Value::as_str) {
                Some(p) => normalize_safe_rel(Path::new(p)),
                None => Some(PathBuf::from(format!("tests/{test_name}.rs"))),
            };
            let fresh = claimed_names.insert(test_name.to_owned());
            if let Some(ref p) = test_path {
                claimed_paths.insert(p.clone());
            }
            if let Some(p) = test_path.filter(|p| {
                fresh
                    && !is_target_disabled(Some(tbl))
                    && is_valid_ident(test_name)
                    && is_standard_test_path(p)
                    && is_regular_file_under(dir, p)
            }) {
                tests.push(TargetSpec {
                    name: test_name.to_owned(),
                    rel_path: p,
                });
            }
        }
    }

    if autotests {
        scan_rs_dir(dir, "tests", &claimed_paths, &claimed_names, &mut tests);
    }

    tests.sort_by(|a, b| a.name.cmp(&b.name));
    Some(tests)
}

fn scan_rs_dir(
    dir: &Path,
    sub: &str,
    claimed_paths: &BTreeSet<PathBuf>,
    claimed_names: &BTreeSet<String>,
    out: &mut Vec<TargetSpec>,
) {
    let sub_path = Path::new(sub);
    if !is_real_dir_under(dir, sub_path) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir.join(sub_path)) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_str) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = file_str.strip_suffix(".rs") else {
            continue;
        };
        let rel_path = sub_path.join(file_str);
        if is_valid_ident(stem)
            && !claimed_paths.contains(&rel_path)
            && !claimed_names.contains(stem)
            && fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_file())
        {
            out.push(TargetSpec {
                name: stem.to_owned(),
                rel_path,
            });
        }
    }
}

fn collect_workspace_path_deps(
    root_manifest: &Value,
    ws_dir: &Path,
    members: &[Member],
    dir_to_idx: &BTreeMap<PathBuf, usize>,
) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    let Some(ws_deps) = root_manifest
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(Value::as_table)
    else {
        return out;
    };
    for (dep_key, dep_val) in ws_deps {
        let Some(tbl) = dep_val.as_table() else {
            continue;
        };
        let Some(path_str) = tbl.get("path").and_then(Value::as_str) else {
            continue;
        };
        let expected_pkg = tbl
            .get("package")
            .and_then(Value::as_str)
            .unwrap_or(dep_key.as_str());
        if let Some(idx) = resolve_dep_member(ws_dir, Path::new(""), path_str, dir_to_idx)
            .filter(|&idx| members[idx].name == expected_pkg)
        {
            out.insert(dep_key.clone(), idx);
        }
    }
    out
}

fn build_reverse_deps(
    ws_dir: &Path,
    members: &[Member],
    manifests: &[Value],
    dir_to_idx: &BTreeMap<PathBuf, usize>,
    ws_deps: &BTreeMap<String, usize>,
) -> (Vec<Vec<usize>>, Vec<Vec<usize>>) {
    let mut rev_normal = vec![Vec::new(); members.len()];
    let mut rev_dev = vec![Vec::new(); members.len()];

    for (consumer_idx, manifest) in manifests.iter().enumerate() {
        let consumer_rel = &members[consumer_idx].rel;
        let mut inspect_table = |tbl: &Table, is_dev: bool| {
            for (dep_key, dep_val) in tbl {
                let Some(dep_tbl) = dep_val.as_table() else {
                    continue;
                };
                let provider = if let Some(path_str) = dep_tbl.get("path").and_then(Value::as_str) {
                    let expected_pkg = dep_tbl
                        .get("package")
                        .and_then(Value::as_str)
                        .unwrap_or(dep_key.as_str());
                    resolve_dep_member(ws_dir, consumer_rel, path_str, dir_to_idx)
                        .filter(|&idx| members[idx].name == expected_pkg)
                } else if dep_tbl.get("workspace").and_then(Value::as_bool) == Some(true) {
                    let ws_key = dep_tbl
                        .get("package")
                        .and_then(Value::as_str)
                        .unwrap_or(dep_key.as_str());
                    ws_deps.get(ws_key).copied()
                } else {
                    None
                };

                if let Some(provider_idx) = provider.filter(|&idx| idx != consumer_idx) {
                    if is_dev {
                        rev_dev[provider_idx].push(consumer_idx);
                    } else {
                        rev_normal[provider_idx].push(consumer_idx);
                    }
                }
            }
        };

        for (section, is_dev) in DEP_SECTIONS {
            if let Some(tbl) = manifest.get(section).and_then(Value::as_table) {
                inspect_table(tbl, is_dev);
            }
        }
        if let Some(targets) = manifest.get("target").and_then(Value::as_table) {
            for cfg_tbl in targets.values().filter_map(Value::as_table) {
                for (section, is_dev) in DEP_SECTIONS {
                    if let Some(tbl) = cfg_tbl.get(section).and_then(Value::as_table) {
                        inspect_table(tbl, is_dev);
                    }
                }
            }
        }
    }

    for list in rev_normal.iter_mut().chain(rev_dev.iter_mut()) {
        list.sort_unstable();
        list.dedup();
    }
    (rev_normal, rev_dev)
}

fn resolve_dep_member(
    ws_dir: &Path,
    consumer_rel: &Path,
    dep_path: &str,
    dir_to_idx: &BTreeMap<PathBuf, usize>,
) -> Option<usize> {
    if dep_path.is_empty() || has_wildcard(dep_path) {
        return None;
    }
    let dep = Path::new(dep_path);
    if dep.is_absolute() {
        return None;
    }

    let mut parts: Vec<OsString> = consumer_rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_os_string()),
            _ => None,
        })
        .collect();
    for comp in dep.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    let resolved_rel: PathBuf = parts.into_iter().collect();
    let &idx = dir_to_idx.get(&resolved_rel)?;
    if join_rel(ws_dir, consumer_rel)
        .join(dep)
        .canonicalize()
        .ok()?
        != join_rel(ws_dir, &resolved_rel)
    {
        return None;
    }
    Some(idx)
}

fn record_direct_targets(
    member_dir: &Path,
    member_idx: usize,
    member: &Member,
    in_member: &Path,
    candidates: &mut BTreeMap<(TestKind, usize, String), usize>,
    downstream_roots: &mut BTreeSet<usize>,
) -> Option<()> {
    if in_member == Path::new("src/lib.rs") {
        if member.has_lib_file {
            add_all_member_targets(member_idx, member, 0, candidates);
            downstream_roots.insert(member_idx);
        }
        return Some(());
    }

    if is_standard_bin_path(in_member) {
        for bin in &member.bins {
            if bin.rel_path == in_member {
                bump_min(candidates, (TestKind::Bin, member_idx, bin.name.clone()), 0);
            }
        }
        add_member_tests(member_idx, member, 0, candidates);
        return Some(());
    }

    let mut comps = in_member.components();
    let first = match comps.next()? {
        Component::Normal(seg) => seg.to_str()?,
        _ => return None,
    };

    if first == "src" {
        if comps.next() == Some(Component::Normal(OsStr::new("bin"))) {
            return None;
        }
        if member.has_lib_file {
            add_all_member_targets(member_idx, member, 0, candidates);
            downstream_roots.insert(member_idx);
        } else if member.has_main_file || !member.bins.is_empty() {
            add_member_bins(member_idx, member, 0, candidates);
            add_member_tests(member_idx, member, 0, candidates);
        }
        return Some(());
    }

    if first == "tests" {
        if is_standard_test_path(in_member) {
            for test in &member.integration_tests {
                if test.rel_path == in_member {
                    bump_min(
                        candidates,
                        (TestKind::Integration, member_idx, test.name.clone()),
                        0,
                    );
                }
            }
            return Some(());
        }
        if let Some(Component::Normal(subdir)) = comps.next() {
            if fs::symlink_metadata(member_dir.join("tests").join(subdir).join("main.rs")).is_ok() {
                return None;
            }
            add_member_tests(member_idx, member, 0, candidates);
            return Some(());
        }
    }

    None
}

fn bfs_downstream(
    members: &[Member],
    rev_normal: &[Vec<usize>],
    rev_dev: &[Vec<usize>],
    roots: &BTreeSet<usize>,
) -> BTreeMap<usize, usize> {
    let mut dists = BTreeMap::new();
    let mut propagated = BTreeSet::new();
    let mut queue = VecDeque::new();

    for &root in roots {
        propagated.insert(root);
        queue.push_back((root, 0usize));
    }

    while let Some((u, dist)) = queue.pop_front() {
        for &v in &rev_normal[u] {
            bump_min(&mut dists, v, dist + 1);
            if members[v].has_lib_file && propagated.insert(v) {
                queue.push_back((v, dist + 1));
            }
        }
        for &v in &rev_dev[u] {
            bump_min(&mut dists, v, dist + 1);
        }
    }

    dists
}

fn add_all_member_targets(
    member_idx: usize,
    member: &Member,
    dist: usize,
    candidates: &mut BTreeMap<(TestKind, usize, String), usize>,
) {
    if member.has_testable_lib {
        bump_min(
            candidates,
            (TestKind::Unit, member_idx, String::new()),
            dist,
        );
    }
    add_member_bins(member_idx, member, dist, candidates);
    add_member_tests(member_idx, member, dist, candidates);
}

fn add_member_bins(
    member_idx: usize,
    member: &Member,
    dist: usize,
    candidates: &mut BTreeMap<(TestKind, usize, String), usize>,
) {
    for bin in &member.bins {
        bump_min(
            candidates,
            (TestKind::Bin, member_idx, bin.name.clone()),
            dist,
        );
    }
}

fn add_member_tests(
    member_idx: usize,
    member: &Member,
    dist: usize,
    candidates: &mut BTreeMap<(TestKind, usize, String), usize>,
) {
    for test in &member.integration_tests {
        bump_min(
            candidates,
            (TestKind::Integration, member_idx, test.name.clone()),
            dist,
        );
    }
}

fn bump_min<K: Ord>(map: &mut BTreeMap<K, usize>, key: K, dist: usize) {
    map.entry(key)
        .and_modify(|cur| *cur = (*cur).min(dist))
        .or_insert(dist);
}

fn find_owning_member(members: &[Member], ws_rel: &Path) -> Option<usize> {
    members
        .iter()
        .enumerate()
        .filter(|(_, m)| m.rel.as_os_str().is_empty() || ws_rel.starts_with(&m.rel))
        .max_by_key(|(_, m)| m.rel.components().count())
        .map(|(idx, _)| idx)
}

fn join_rel(base: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rel)
    }
}

fn strip_rel<'a>(path: &'a Path, prefix: &Path) -> Option<&'a Path> {
    if prefix.as_os_str().is_empty() {
        Some(path)
    } else {
        path.strip_prefix(prefix).ok()
    }
}

fn read_manifest(dir: &Path) -> Option<Value> {
    let path = dir.join("Cargo.toml");
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    fs::read_to_string(path).ok()?.parse().ok()
}

fn is_target_disabled(table: Option<&Table>) -> bool {
    let Some(t) = table else {
        return false;
    };
    t.get("test").and_then(Value::as_bool) == Some(false)
        || t.get("harness").and_then(Value::as_bool) == Some(false)
        || t.get("required-features")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
}

fn is_valid_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphanumeric() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn has_wildcard(s: &str) -> bool {
    s.contains(['*', '?', '[', ']'])
}

fn normalize_member_rel(raw: &str) -> Option<PathBuf> {
    if raw.is_empty() || has_wildcard(raw) {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn normalize_safe_rel(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn check_no_symlink_prefix(base_canon: &Path, rel: &Path) -> Option<fs::Metadata> {
    let mut cur = base_canon.to_path_buf();
    let mut last_meta = None;
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return None;
        };
        cur.push(seg);
        let meta = fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        last_meta = Some(meta);
    }
    last_meta
}

fn is_regular_file_under(base_canon: &Path, rel: &Path) -> bool {
    check_no_symlink_prefix(base_canon, rel).is_some_and(|meta| meta.is_file())
}

fn is_real_dir_under(base_canon: &Path, rel: &Path) -> bool {
    check_no_symlink_prefix(base_canon, rel).is_some_and(|meta| meta.is_dir())
}

fn is_safe_changed_under(base_canon: &Path, rel: &Path) -> bool {
    let comps: Vec<_> = rel.components().collect();
    if comps.is_empty() {
        return false;
    }
    let mut cur = base_canon.to_path_buf();
    for (idx, comp) in comps.iter().enumerate() {
        let Component::Normal(seg) = comp else {
            return false;
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let is_last = idx + 1 == comps.len();
                if meta.file_type().is_symlink()
                    || (is_last && !meta.is_file())
                    || (!is_last && !meta.is_dir())
                {
                    return false;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return false,
        }
    }
    true
}

fn has_nested_manifest(member_dir: &Path, in_member: &Path) -> bool {
    let Some(parent) = in_member.parent() else {
        return false;
    };
    let mut cur = member_dir.to_path_buf();
    for comp in parent.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            if fs::symlink_metadata(cur.join("Cargo.toml")).is_ok() {
                return true;
            }
        }
    }
    false
}

fn is_standard_bin_path(rel: &Path) -> bool {
    if rel == Path::new("src/main.rs") {
        return true;
    }
    let mut comps = rel.components();
    matches!(
        (comps.next(), comps.next(), comps.next(), comps.next()),
        (
            Some(Component::Normal(a)),
            Some(Component::Normal(b)),
            Some(Component::Normal(c)),
            None,
        ) if a.to_str() == Some("src")
            && b.to_str() == Some("bin")
            && c.to_str().is_some_and(|s| s.ends_with(".rs"))
    )
}

fn is_standard_test_path(rel: &Path) -> bool {
    let mut comps = rel.components();
    matches!(
        (comps.next(), comps.next(), comps.next()),
        (
            Some(Component::Normal(a)),
            Some(Component::Normal(b)),
            None,
        ) if a.to_str() == Some("tests") && b.to_str().is_some_and(|s| s.ends_with(".rs"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }

    fn pkg_toml(name: &str, extra: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{extra}")
    }

    fn label(s: &str) -> Label {
        Label::parse(s).unwrap()
    }

    #[test]
    fn direct_then_downstream_path_deps_ordered_and_deduplicated() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/prices\", \"crates/report\", \"crates/cli\"]\n",
        );
        write(root, "crates/prices/Cargo.toml", &pkg_toml("prices", ""));
        write(
            root,
            "crates/prices/src/lib.rs",
            "pub fn rate() -> i32 { 1 }\n",
        );
        write(
            root,
            "crates/report/Cargo.toml",
            &pkg_toml(
                "report",
                "[dependencies]\nprices = { path = \"../prices\" }\n",
            ),
        );
        write(root, "crates/report/src/lib.rs", "pub fn render() {}\n");
        write(
            root,
            "crates/report/tests/invoice.rs",
            "#[test] fn ok() {}\n",
        );
        write(
            root,
            "crates/cli/Cargo.toml",
            &pkg_toml("cli", "[dependencies]\nreport = { path = \"../report\" }\n"),
        );
        write(root, "crates/cli/src/main.rs", "fn main() {}\n");
        write(root, "crates/cli/tests/e2e.rs", "#[test] fn run() {}\n");

        let target = label("//:app");
        assert_eq!(
            suggest(root, &target, &[PathBuf::from("crates/prices/src/lib.rs")]),
            vec![
                "//:app[test:unit:prices]",
                "//:app[test:unit:report]",
                "//:app[test:integration:report:invoice]",
                "//:app[test:bin:cli:cli]",
                "//:app[test:integration:cli:e2e]",
            ]
        );

        // Editing both an upstream lib and a downstream integration test keeps
        // the directly edited test at direct rank without duplicates.
        assert_eq!(
            suggest(
                root,
                &target,
                &[
                    PathBuf::from("crates/prices/src/lib.rs"),
                    PathBuf::from("crates/report/tests/invoice.rs"),
                    PathBuf::from("./crates/prices/src/lib.rs"),
                ],
            ),
            vec![
                "//:app[test:unit:prices]",
                "//:app[test:integration:report:invoice]",
                "//:app[test:unit:report]",
                "//:app[test:bin:cli:cli]",
                "//:app[test:integration:cli:e2e]",
            ]
        );
    }

    #[test]
    fn workspace_deps_dev_deps_and_target_deps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "rust/Cargo.toml",
            concat!(
                "[workspace]\n",
                "members = [\"crates/prices\", \"crates/report\", \"crates/after_dev\", \"crates/unix_only\"]\n",
                "[workspace.dependencies]\n",
                "prices = { path = \"crates/prices\" }\n",
            ),
        );
        write(
            root,
            "rust/crates/prices/Cargo.toml",
            &pkg_toml("prices", ""),
        );
        write(root, "rust/crates/prices/src/lib.rs", "pub fn p() {}\n");
        write(
            root,
            "rust/crates/report/Cargo.toml",
            &pkg_toml("report", "[dev-dependencies]\nprices.workspace = true\n"),
        );
        write(root, "rust/crates/report/src/lib.rs", "pub fn r() {}\n");
        write(
            root,
            "rust/crates/report/tests/invoice.rs",
            "#[test] fn t() {}\n",
        );
        write(
            root,
            "rust/crates/after_dev/Cargo.toml",
            &pkg_toml(
                "after-dev",
                "[dependencies]\nreport = { path = \"../report\" }\n",
            ),
        );
        write(root, "rust/crates/after_dev/src/lib.rs", "pub fn a() {}\n");
        write(
            root,
            "rust/crates/unix_only/Cargo.toml",
            &pkg_toml(
                "unix-only",
                "[target.'cfg(unix)'.dependencies]\np = { package = \"prices\", path = \"../prices\" }\n",
            ),
        );
        write(root, "rust/crates/unix_only/src/lib.rs", "pub fn u() {}\n");

        // Subtarget on the input label is stripped; dev-dep reaches `report`
        // without propagating transitively to `after-dev`.
        let target = label("//rust:ws[check]");
        assert_eq!(
            suggest(
                root,
                &target,
                &[PathBuf::from("rust/crates/prices/src/lib.rs")],
            ),
            vec![
                "//rust:ws[test:unit:prices]",
                "//rust:ws[test:unit:report]",
                "//rust:ws[test:unit:unix-only]",
                "//rust:ws[test:integration:report:invoice]",
            ]
        );
    }

    #[test]
    fn focused_main_bin_and_integration_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/app\", \"crates/consumer\"]\n",
        );
        write(root, "crates/app/Cargo.toml", &pkg_toml("app", ""));
        write(root, "crates/app/src/lib.rs", "pub fn lib_fn() {}\n");
        write(root, "crates/app/src/main.rs", "fn main() {}\n");
        write(root, "crates/app/tests/cli.rs", "#[test] fn cli() {}\n");
        write(root, "crates/app/tests/other.rs", "#[test] fn other() {}\n");
        write(
            root,
            "crates/app/tests/common/mod.rs",
            "pub fn helper() {}\n",
        );
        write(
            root,
            "crates/consumer/Cargo.toml",
            &pkg_toml("consumer", "[dependencies]\napp = { path = \"../app\" }\n"),
        );
        write(root, "crates/consumer/src/lib.rs", "pub fn c() {}\n");

        let target = label("//:ws");
        assert_eq!(
            suggest(root, &target, &[PathBuf::from("crates/app/src/main.rs")]),
            vec![
                "//:ws[test:bin:app:app]",
                "//:ws[test:integration:app:cli]",
                "//:ws[test:integration:app:other]",
            ]
        );
        assert_eq!(
            suggest(root, &target, &[PathBuf::from("crates/app/tests/cli.rs")]),
            vec!["//:ws[test:integration:app:cli]"]
        );
        assert_eq!(
            suggest(
                root,
                &target,
                &[PathBuf::from("crates/app/tests/common/mod.rs")],
            ),
            vec![
                "//:ws[test:integration:app:cli]",
                "//:ws[test:integration:app:other]",
            ]
        );
    }

    #[test]
    fn skips_disabled_and_nonexistent_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/prices\", \"crates/report\", \"crates/no_auto\"]\n",
        );
        write(
            root,
            "crates/prices/Cargo.toml",
            &pkg_toml("prices", "[lib]\ntest = false\n"),
        );
        write(root, "crates/prices/src/lib.rs", "pub fn p() {}\n");
        write(
            root,
            "crates/report/Cargo.toml",
            &pkg_toml(
                "report",
                concat!(
                    "[dependencies]\nprices = { path = \"../prices\" }\n",
                    "[[bin]]\nname = \"report\"\npath = \"src/main.rs\"\ntest = false\n",
                    "[[test]]\nname = \"disabled\"\ntest = false\n",
                    "[[test]]\nname = \"no_harness\"\nharness = false\n",
                    "[[test]]\nname = \"gated\"\nrequired-features = [\"extra\"]\n",
                    "[[test]]\nname = \"ghost\"\n",
                    "[[test]]\nname = \"billing\"\npath = \"tests/invoice.rs\"\n",
                ),
            ),
        );
        write(root, "crates/report/src/main.rs", "fn main() {}\n");
        write(
            root,
            "crates/report/tests/disabled.rs",
            "#[test] fn a() {}\n",
        );
        write(root, "crates/report/tests/no_harness.rs", "fn main() {}\n");
        write(root, "crates/report/tests/gated.rs", "#[test] fn g() {}\n");
        write(
            root,
            "crates/report/tests/invoice.rs",
            "#[test] fn i() {}\n",
        );
        write(
            root,
            "crates/no_auto/Cargo.toml",
            &pkg_toml(
                "no-auto",
                "autolib = false\nautobins = false\nautotests = false\n",
            ),
        );
        write(root, "crates/no_auto/src/lib.rs", "pub fn x() {}\n");
        write(root, "crates/no_auto/src/main.rs", "fn main() {}\n");
        write(root, "crates/no_auto/tests/t.rs", "#[test] fn t() {}\n");

        let target = label("//:ws");
        assert_eq!(
            suggest(root, &target, &[PathBuf::from("crates/prices/src/lib.rs")]),
            vec!["//:ws[test:integration:report:billing]"]
        );
        assert!(suggest(
            root,
            &target,
            &[PathBuf::from("crates/report/tests/deleted.rs")]
        )
        .is_empty());
        assert!(suggest(root, &target, &[PathBuf::from("crates/no_auto/src/lib.rs")]).is_empty());
    }

    #[test]
    fn rejects_wildcards_excluded_unlisted_nested_and_uncertain_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/prices\", \"crates/excluded\"]\nexclude = [\"crates/excluded\"]\n",
        );
        write(root, "crates/prices/Cargo.toml", &pkg_toml("prices", ""));
        write(root, "crates/prices/src/lib.rs", "pub fn p() {}\n");
        write(root, "crates/prices/build.rs", "fn main() {}\n");
        write(
            root,
            "crates/prices/nested/Cargo.toml",
            &pkg_toml("nested", ""),
        );
        write(root, "crates/prices/nested/src/lib.rs", "pub fn n() {}\n");
        write(
            root,
            "crates/prices/src/sub/Cargo.toml",
            &pkg_toml("sub", ""),
        );
        write(root, "crates/prices/src/sub/src/lib.rs", "pub fn s() {}\n");
        write(
            root,
            "crates/excluded/Cargo.toml",
            &pkg_toml("excluded", ""),
        );
        write(root, "crates/excluded/src/lib.rs", "pub fn e() {}\n");
        write(
            root,
            "crates/unlisted/Cargo.toml",
            &pkg_toml("unlisted", ""),
        );
        write(root, "crates/unlisted/src/lib.rs", "pub fn u() {}\n");

        let target = label("//:ws");
        assert_eq!(
            suggest(root, &target, &[PathBuf::from("crates/prices/src/lib.rs")]),
            vec!["//:ws[test:unit:prices]"]
        );
        for rel in [
            "crates/excluded/src/lib.rs",
            "crates/unlisted/src/lib.rs",
            "crates/prices/nested/src/lib.rs",
            "crates/prices/src/sub/src/lib.rs",
            "crates/prices/build.rs",
            "crates/prices/Cargo.toml",
        ] {
            assert!(
                suggest(root, &target, &[PathBuf::from(rel)]).is_empty(),
                "expected empty for {rel}"
            );
        }
        assert!(suggest(root, &target, &[]).is_empty());

        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\"]\n",
        );
        assert!(suggest(root, &target, &[PathBuf::from("crates/prices/src/lib.rs")]).is_empty());
    }

    #[test]
    fn avoids_unsafe_paths_and_invalid_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/prices\"]\n",
        );
        write(root, "crates/prices/Cargo.toml", &pkg_toml("prices", ""));
        write(root, "crates/prices/src/lib.rs", "pub fn p() {}\n");
        write(root, "crates/prices/tests/good.rs", "#[test] fn ok() {}\n");
        write(
            root,
            "crates/prices/tests/bad name.rs",
            "#[test] fn bad() {}\n",
        );
        write(
            root,
            "crates/prices/tests/a..b.rs",
            "#[test] fn dots() {}\n",
        );
        write(
            root,
            "crates/prices/tests/-dash.rs",
            "#[test] fn dash() {}\n",
        );

        let target = label("//:ws");
        let got = suggest(root, &target, &[PathBuf::from("crates/prices/src/lib.rs")]);
        assert_eq!(
            got,
            vec![
                "//:ws[test:unit:prices]",
                "//:ws[test:integration:prices:good]"
            ]
        );
        for selector in &got {
            assert!(Label::parse(selector).is_ok(), "invalid label {selector}");
        }

        assert!(suggest(root, &target, &[PathBuf::from("../outside/src/lib.rs")]).is_empty());
        assert!(suggest(root, &target, &[root.join("crates/prices/src/lib.rs")]).is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(
                root.join("crates/prices/tests/good.rs"),
                root.join("crates/prices/tests/linked.rs"),
            )
            .unwrap();
            assert_eq!(
                suggest(root, &target, &[PathBuf::from("crates/prices/src/lib.rs")]),
                vec![
                    "//:ws[test:unit:prices]",
                    "//:ws[test:integration:prices:good]",
                ]
            );
            assert!(suggest(
                root,
                &target,
                &[PathBuf::from("crates/prices/tests/linked.rs")]
            )
            .is_empty());
        }
    }
}
