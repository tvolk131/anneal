//! Read-only workspace facts shared by project discovery (`anneal init`, `--infer`,
//! native command discovery), `anneal doctor` and `anneal audit`.
//!
//! The shared helpers below inspect files only. The scan module may query Git for
//! a proposed BUILD filename when initializing. No scanner invokes package managers or
//! toolchains. Callers keep their own scan bounds and file-size limits; helpers that
//! take already-read text (`pnpm_workspace_packages`) leave the read policy to them.

pub(crate) mod scan;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

// ---------------------------------------------------------------------------
// Node workspaces
// ---------------------------------------------------------------------------

/// Member patterns from `package.json` `workspaces` (array or `{ packages: [...] }`).
pub(crate) fn package_json_workspaces(pkg: &Value) -> Vec<String> {
    pkg.get("workspaces")
        .and_then(|w| {
            w.as_array()
                .or_else(|| w.get("packages").and_then(Value::as_array))
        })
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Audit also inspects loosely formatted list entries. Scaffolding and native
/// discovery require indented items under a top-level packages key.
#[derive(Clone, Copy)]
pub(crate) enum PnpmList {
    Project,
    Audit,
}

pub(crate) fn pnpm_workspace_packages(yaml: &str, policy: PnpmList) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_packages = false;
    for line in yaml.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let top = !line.starts_with([' ', '\t']);
        let item = match policy {
            PnpmList::Project if top => {
                in_packages = t == "packages:";
                continue;
            }
            PnpmList::Project => t
                .strip_prefix("- ")
                .map(|v| v.trim().trim_matches(['\'', '"'])),
            PnpmList::Audit if t.starts_with("packages:") => {
                in_packages = true;
                continue;
            }
            PnpmList::Audit => t
                .strip_prefix('-')
                .map(|v| v.trim().trim_matches('"').trim_matches('\'').trim()),
        };
        if let Some(pattern) = item {
            if in_packages && !pattern.is_empty() {
                out.push(pattern.to_owned());
            }
        } else if top {
            in_packages = false;
        }
    }
    out
}

/// Whether `rel` (a `/`-separated path relative to the workspace root) is a member
/// selected by workspace `patterns` (`dir`, `dir/*`, `dir/**`, `*`, `!negation`;
/// the last matching pattern wins). The workspace root itself is never a member.
pub(crate) fn workspace_member_matches(patterns: &[String], rel: &str) -> bool {
    let rel = rel.trim_matches('/');
    if rel.is_empty() || patterns.is_empty() {
        return false;
    }
    let mut matched = false;
    for raw in patterns {
        let (neg, pat) = match raw.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, raw.as_str()),
        };
        let pat = pat.trim_start_matches("./").trim_matches('/');
        if pat.is_empty() {
            continue;
        }
        let hit = if let Some(prefix) = pat.strip_suffix("/**") {
            rel.strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
        } else if let Some(prefix) = pat.strip_suffix("/*") {
            rel.strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
        } else if pat == "*" {
            !rel.contains('/')
        } else {
            rel == pat
        };
        if hit {
            matched = !neg;
        }
    }
    matched
}

// ---------------------------------------------------------------------------
// pnpm pins vs. the provisioned Node toolchain
// ---------------------------------------------------------------------------

pub(crate) fn parse_exact_semver(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let ver = trimmed.strip_prefix("==").unwrap_or(trimmed).trim();
    let mut parts = ver.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if [major, minor, patch]
        .iter()
        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    {
        Some(ver.to_owned())
    } else {
        None
    }
}

struct NodeTools {
    bins: Vec<PathBuf>,
    pnpm: Option<PathBuf>,
}

fn node_tools() -> Option<NodeTools> {
    let path = PathBuf::from(std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST")?);
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 2 * 1024 * 1024 {
        return None;
    }
    let val: Value = serde_json::from_slice(&fs::read(&path).ok()?).ok()?;
    let tools = val
        .get("toolchains")?
        .get("node")?
        .get("tools")?
        .as_object()?;
    let mut dirs = Vec::new();
    for key in ["pnpm", "node", "npm"] {
        if let Some(parent) = tools
            .get(key)
            .and_then(Value::as_str)
            .and_then(|p| Path::new(p).parent())
        {
            let parent = parent.to_path_buf();
            if !dirs.contains(&parent) {
                dirs.push(parent);
            }
        }
    }
    (!dirs.is_empty()).then(|| NodeTools {
        bins: dirs,
        pnpm: tools.get("pnpm").and_then(Value::as_str).map(PathBuf::from),
    })
}

pub(crate) fn toolchain_manifest_node_bins() -> Option<Vec<PathBuf>> {
    Some(node_tools()?.bins)
}

fn nix_pnpm_version(path: &Path) -> Option<String> {
    let name = path
        .strip_prefix("/nix/store")
        .ok()?
        .components()
        .next()?
        .as_os_str()
        .to_str()?;
    parse_exact_semver(name.split_once('-')?.1.strip_prefix("pnpm-")?)
}

fn package_json(dir: &Path, limit: u64) -> Option<Value> {
    let path = dir.join("package.json");
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Read installation metadata without running a package manager or its launcher.
fn compare_pnpm(
    package: &Path,
    bins: &[PathBuf],
    limit: u64,
    declared: Option<String>,
) -> Option<(String, String)> {
    let project = package_json(package, limit)?;
    let pin = project["packageManager"].as_str()?.strip_prefix("pnpm@")?;
    let wanted = parse_exact_semver(pin.split('+').next()?)?;
    let actual = declared.or_else(|| {
        let exe = bins.iter().map(|b| b.join("pnpm")).find(|p| p.is_file())?;
        if let Some(version) = nix_pnpm_version(&exe) {
            return Some(version);
        }
        let exe = exe.canonicalize().ok()?;
        let bin = exe.parent()?;
        if !bin.ends_with("bin") {
            return None;
        }
        let installed = package_json(bin.parent()?, limit)?;
        if installed["name"] != "pnpm" {
            return None;
        }
        parse_exact_semver(installed["version"].as_str()?)
    })?;
    (wanted != actual).then_some((wanted, actual))
}

pub(crate) fn pnpm_pin_mismatch(package: &Path, bins: &[PathBuf]) -> Option<(String, String)> {
    compare_pnpm(package, bins, 1024 * 1024, None)
}

/// Adoption can read the declared version even before the Nix path is realized.
pub(crate) fn active_pnpm_pin_mismatch(package: &Path) -> Option<(String, String)> {
    let tools = node_tools()?;
    compare_pnpm(
        package,
        &tools.bins,
        128 * 1024,
        tools.pnpm.as_deref().and_then(nix_pnpm_version),
    )
}

pub(crate) fn toml_configures_toolchains(text: &str) -> bool {
    let Ok(val) = text.parse::<toml::Value>() else {
        return false;
    };
    let Some(tc) = val.get("toolchains").and_then(toml::Value::as_table) else {
        return false;
    };
    tc.get("provider").and_then(toml::Value::as_str).is_some() || tc.values().any(|v| v.is_table())
}

// ---------------------------------------------------------------------------
// Cargo and Python manifests
// ---------------------------------------------------------------------------

/// Whether a member manifest inherits from a Cargo workspace (`x.workspace = true` in
/// `[package]` or dependency tables, or `[lints] workspace = true`).
pub(crate) fn cargo_uses_workspace_inheritance(manifest: &toml::Value) -> bool {
    manifest
        .get("lints")
        .and_then(|t| t.get("workspace"))
        .and_then(toml::Value::as_bool)
        == Some(true)
        || inherits_package_or_dependencies(manifest)
}

pub(crate) fn inherits_package_or_dependencies(manifest: &toml::Value) -> bool {
    let has_ws_true = |tbl: &toml::map::Map<String, toml::Value>| {
        tbl.values().any(|v| {
            v.as_table()
                .and_then(|t| t.get("workspace"))
                .and_then(toml::Value::as_bool)
                == Some(true)
        })
    };
    if let Some(pkg) = manifest.get("package").and_then(toml::Value::as_table) {
        if has_ws_true(pkg) {
            return true;
        }
    }
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(tbl) = manifest.get(section).and_then(toml::Value::as_table) {
            if has_ws_true(tbl) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn has_pinned_wheel(pkg: &toml::Value) -> bool {
    pkg.get("wheels")
        .and_then(toml::Value::as_array)
        .is_some_and(|wheels| {
            wheels.iter().any(|wheel| {
                let string = |key: &str| wheel.get(key).and_then(toml::Value::as_str);
                string("url")
                    .is_some_and(|url| url.starts_with("https://") && url.ends_with(".whl"))
                    && string("hash")
                        .and_then(|h| h.strip_prefix("sha256:"))
                        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            })
        })
}

// ---------------------------------------------------------------------------
// Lockfile ignore rules
// ---------------------------------------------------------------------------

/// Check `.gitignore` files along the ancestor chain from `root` to `root/dir_rel`
/// for a rule ignoring `Cargo.lock` (pure file inspection; never spawns Git).
pub(crate) fn gitignore_ignores_cargo_lock(root: &Path, dir_rel: &Path) -> bool {
    gitignore_ignores_file(root, dir_rel, "Cargo.lock")
}

/// Check `.gitignore` files along the ancestor chain from `root` to `root/dir_rel`
/// for a rule ignoring `filename` (exact match or simple `*` wildcard glob; pure
/// file inspection, never spawns Git).
pub(crate) fn gitignore_ignores_file(root: &Path, dir_rel: &Path, filename: &str) -> bool {
    let mut ignored = false;
    let ancestors: Vec<&Path> = dir_rel.ancestors().collect();
    for base in ancestors.into_iter().rev() {
        let gi = root.join(base).join(".gitignore");
        if !fs::symlink_metadata(&gi).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let Ok(contents) = fs::read_to_string(&gi) else {
            continue;
        };
        let sub = dir_rel.strip_prefix(base).unwrap_or(Path::new(""));
        let sub_str = sub.to_string_lossy().replace('\\', "/");
        let expected_anchored = if sub_str.is_empty() {
            filename.to_owned()
        } else {
            format!("{sub_str}/{filename}")
        };
        for raw_line in contents.lines() {
            let line = raw_line.trim_end_matches(['\r', ' ', '\t']);
            if line.is_empty() || line.starts_with('#') || line.ends_with('/') {
                continue;
            }
            let (negated, rest) = match line.strip_prefix('!') {
                Some(r) => (true, r),
                None => (false, line),
            };
            let (anchored, pat) = if let Some(unanchored) = rest.strip_prefix("**/") {
                (unanchored.contains('/'), unanchored)
            } else if let Some(rooted) = rest.strip_prefix('/') {
                (true, rooted)
            } else {
                (rest.contains('/'), rest)
            };
            let hit = if anchored {
                simple_glob_match(pat, &expected_anchored)
            } else {
                simple_glob_match(pat, filename)
            };
            if hit {
                ignored = !negated;
            }
        }
    }
    ignored
}

/// Match a filename or relative path against a simple `.gitignore` pattern
/// supporting `*` (non-`/` wildcard). Used only for static lockfile diagnostics.
fn simple_glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == text;
    }
    if pattern.contains('/') != text.contains('/') {
        return false;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = text;
    if let Some(first) = parts.first() {
        let Some(after) = rest.strip_prefix(first) else {
            return false;
        };
        rest = after;
    }
    for part in &parts[1..parts.len() - 1] {
        if part.is_empty() {
            continue;
        }
        let Some(pos) = rest.find(part) else {
            return false;
        };
        if rest[..pos].contains('/') {
            return false;
        }
        rest = &rest[pos + part.len()..];
    }
    if let Some(last) = parts.last() {
        let Some(before) = rest.strip_suffix(last) else {
            return false;
        };
        if before.contains('/') {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn package_json_workspaces_accepts_array_and_object_forms() {
        let array = serde_json::json!({"workspaces": ["packages/*", " ", "apps/web"]});
        assert_eq!(
            package_json_workspaces(&array),
            strings(&["packages/*", "apps/web"])
        );
        let object = serde_json::json!({"workspaces": {"packages": ["libs/**"]}});
        assert_eq!(package_json_workspaces(&object), strings(&["libs/**"]));
        assert!(package_json_workspaces(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn pnpm_list_retains_audit_and_project_detection_policies() {
        assert!(pnpm_workspace_packages("packages:\n- libs/*\n", PnpmList::Project).is_empty());
        let yaml = "# comment\npackages:\n  - 'packages/*'\n  - \"apps/**\"\n  # nested comment\n  - '!**/test/**'\ncatalog:\n  - not-a-package\n";
        assert_eq!(
            pnpm_workspace_packages(yaml, PnpmList::Project),
            strings(&["packages/*", "apps/**", "!**/test/**"])
        );
        assert_eq!(
            pnpm_workspace_packages(
                "packages:\n- libs/*\n- tools\nonlyBuiltDependencies:\n- esbuild\n",
                PnpmList::Audit
            ),
            strings(&["libs/*", "tools"])
        );
        assert!(pnpm_workspace_packages("- stray\nother:\n  - x\n", PnpmList::Audit).is_empty());
    }

    #[test]
    fn workspace_member_matches_follows_last_pattern_and_never_the_root() {
        let ws = strings(&["packages/*", "tools/**", "apps/web", "!packages/ignored"]);
        assert!(workspace_member_matches(&ws, "packages/base"));
        assert!(!workspace_member_matches(&ws, "packages/ignored"));
        assert!(!workspace_member_matches(&ws, "packages/base/nested"));
        assert!(workspace_member_matches(&ws, "tools/a/b"));
        assert!(!workspace_member_matches(&ws, "tools"));
        assert!(workspace_member_matches(&ws, "/apps/web/"));
        assert!(!workspace_member_matches(&ws, "apps/web/src"));
        assert!(!workspace_member_matches(&ws, ""));
        assert!(workspace_member_matches(&strings(&["*"]), "top"));
        assert!(!workspace_member_matches(&strings(&["*"]), "top/nested"));
    }

    #[test]
    fn cargo_workspace_inheritance_covers_package_lints_and_dependencies() {
        let parse = |s: &str| s.parse::<toml::Value>().unwrap();
        assert!(cargo_uses_workspace_inheritance(&parse(
            "[package]\nname = \"a\"\nversion.workspace = true\n"
        )));
        assert!(cargo_uses_workspace_inheritance(&parse(
            "[package]\nname = \"a\"\n[lints]\nworkspace = true\n"
        )));
        assert!(cargo_uses_workspace_inheritance(&parse(
            "[package]\nname = \"a\"\n[dev-dependencies]\nserde = { workspace = true }\n"
        )));
        assert!(!cargo_uses_workspace_inheritance(&parse(
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dependencies]\nserde = \"1\"\n"
        )));
    }

    #[test]
    fn pnpm_pin_mismatch_distinguishes_declared_and_installed_versions() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("app");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("package.json"),
            r#"{"packageManager":"pnpm@9.0.0"}"#,
        )
        .unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        // Not a standard install and not under /nix/store: inconclusive.
        fs::write(bin.join("pnpm"), "never run me").unwrap();
        assert_eq!(
            pnpm_pin_mismatch(&project, std::slice::from_ref(&bin)),
            None
        );
        assert_eq!(pnpm_pin_mismatch(&project, &[]), None);
        let version = nix_pnpm_version(Path::new("/nix/store/abc-pnpm-10.1.0/bin/pnpm"));
        assert_eq!(
            compare_pnpm(&project, &[], 128 * 1024, version),
            Some(("9.0.0".into(), "10.1.0".into()))
        );
        assert_eq!(compare_pnpm(&project, &[], 8, Some("10.1.0".into())), None);
    }
}
