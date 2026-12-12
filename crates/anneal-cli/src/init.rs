//! `anneal init`: non-destructive workspace scaffolding.
//!
//! Scans an existing repository for Cargo workspaces, pnpm workspaces, and
//! Nickel files and emits starter `BUILD` file(s) and `anneal.toml` **without
//! ever overwriting existing files**.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::toolchain_cmd::{self, AddOptions};

const SKIP_DIRS: &[&str] = &[
    ".git",
    ".anneal",
    "target",
    "node_modules",
    "vendor",
    ".venv",
    "dist",
    "build",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedToolchain {
    pub preset: String,
    pub version: String,
    pub source: String,
}

pub fn detect_toolchain_hints(root: &Path) -> Vec<DetectedToolchain> {
    let mut hints = Vec::new();

    // Rust: `rust-toolchain.toml` or `rust-toolchain`
    if let Ok(text) = fs::read_to_string(root.join("rust-toolchain.toml")) {
        if let Ok(val) = text.parse::<toml::Value>() {
            if let Some(ch) = val
                .get("toolchain")
                .and_then(|t| t.get("channel"))
                .and_then(|c| c.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                hints.push(DetectedToolchain {
                    preset: "rust".to_owned(),
                    version: ch.to_owned(),
                    source: "rust-toolchain.toml".to_owned(),
                });
            }
        }
    } else if let Ok(text) = fs::read_to_string(root.join("rust-toolchain")) {
        if let Some(ch) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
            hints.push(DetectedToolchain {
                preset: "rust".to_owned(),
                version: ch.to_owned(),
                source: "rust-toolchain".to_owned(),
            });
        }
    }

    // Node: `.node-version` or `.nvmrc`
    for file in [".node-version", ".nvmrc"] {
        if let Ok(text) = fs::read_to_string(root.join(file)) {
            if let Some(raw) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                let ver = raw.strip_prefix('v').unwrap_or(raw);
                if ver.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                    hints.push(DetectedToolchain {
                        preset: "node".to_owned(),
                        version: ver.to_owned(),
                        source: file.to_owned(),
                    });
                    break;
                }
            }
        }
    }

    // pnpm: root or immediate subdir `package.json` `"packageManager": "pnpm@10.6.0"`
    let mut pkg_candidates = vec![root.join("package.json")];
    if let Ok(rd) = fs::read_dir(root) {
        for entry in rd.flatten() {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                let name = entry.file_name();
                if let Some(s) = name.to_str() {
                    if !s.starts_with('.') && !SKIP_DIRS.contains(&s) {
                        pkg_candidates.push(entry.path().join("package.json"));
                    }
                }
            }
        }
    }
    for pkg_path in pkg_candidates {
        if let Ok(text) = fs::read_to_string(&pkg_path) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                if let Some(pm) = val.get("packageManager").and_then(|v| v.as_str()) {
                    if let Some(ver) = pm.strip_prefix("pnpm@") {
                        let clean = ver.split('+').next().unwrap_or(ver).trim();
                        if !clean.is_empty() {
                            let rel = pkg_path
                                .strip_prefix(root)
                                .unwrap_or(&pkg_path)
                                .display()
                                .to_string();
                            hints.push(DetectedToolchain {
                                preset: "pnpm".to_owned(),
                                version: clean.to_owned(),
                                source: rel,
                            });
                            break;
                        }
                    }
                }
            }
        }
    }

    // Go: `go.mod` `go 1.24.1`
    if let Ok(text) = fs::read_to_string(root.join("go.mod")) {
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("go ") {
                let ver = rest.trim();
                if ver.split('.').count() >= 3 {
                    hints.push(DetectedToolchain {
                        preset: "go".to_owned(),
                        version: ver.to_owned(),
                        source: "go.mod".to_owned(),
                    });
                }
                break;
            }
        }
    }

    hints
}

pub fn run(root: &Path, dry_run: bool, pin_toolchains: bool) -> Result<i32, String> {
    let mut planned: BTreeMap<PathBuf, String> = BTreeMap::new();

    // Scan root + immediate subdirectories (up to depth 2) for Cargo / pnpm / Nickel.
    let mut candidate_dirs = vec![PathBuf::new()];
    collect_candidate_dirs(root, Path::new(""), 0, 2, &mut candidate_dirs);

    // If root has a Cargo workspace, remember its member dirs so we don't emit
    // redundant nested `cargo_workspace` targets inside workspace members.
    let root_has_cargo = root.join("Cargo.toml").is_file();

    for rel in candidate_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        let mut stanzas = Vec::new();

        // 1. Cargo workspace / package (at root, or standalone subdir when root isn't Cargo).
        if dir.join("Cargo.toml").is_file() && (rel.as_os_str().is_empty() || !root_has_cargo) {
            let target_name = cargo_target_name(&dir, &rel);
            stanzas.push(format!("cargo_workspace(name = \"{target_name}\")\n"));
        }

        // 2. pnpm workspace (`package.json` + `pnpm-lock.yaml`).
        if dir.join("package.json").is_file() && dir.join("pnpm-lock.yaml").is_file() {
            let target_name = pnpm_target_name(&dir, &rel, !stanzas.is_empty());
            let scripts_block = infer_pnpm_scripts(&dir.join("package.json"));
            if scripts_block.is_empty() {
                stanzas.push(format!("pnpm_workspace(name = \"{target_name}\")\n"));
            } else {
                stanzas.push(format!(
                    "pnpm_workspace(\n    name = \"{target_name}\",\n    scripts = {{\n{scripts_block}    }},\n)\n"
                ));
            }
        }

        // 3. Top-level `.ncl` files in this directory.
        let mut ncl_files = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("ncl") {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        ncl_files.push(name.to_owned());
                    }
                }
            }
        }
        ncl_files.sort();
        for file in ncl_files {
            let stem = Path::new(&file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("config");
            let name = sanitize_target_name(stem);
            stanzas.push(format!(
                "nickel_eval(\n    name = \"{name}\",\n    src = \"{file}\",\n)\n"
            ));
        }

        if !stanzas.is_empty() {
            let build_rel = if rel.as_os_str().is_empty() {
                PathBuf::from("BUILD")
            } else {
                rel.join("BUILD")
            };
            planned.insert(build_rel, stanzas.join("\n"));
        }
    }

    // Always offer a starter `anneal.toml` at workspace root.
    planned.insert(PathBuf::from("anneal.toml"), starter_anneal_toml());

    let mut created = 0usize;
    let mut skipped = 0usize;
    for (rel, content) in &planned {
        let abs = root.join(rel);
        if abs.exists() {
            println!("  skipped  {} (already exists)", rel.display());
            skipped += 1;
            continue;
        }
        if dry_run {
            println!("  would create  {}", rel.display());
            for line in content.lines() {
                println!("    | {line}");
            }
            created += 1;
        } else {
            if let Some(parent) = abs.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("creating `{}`: {e}", parent.display()))?;
            }
            fs::write(&abs, content).map_err(|e| format!("writing `{}`: {e}", abs.display()))?;
            println!("  created  {}", rel.display());
            created += 1;
        }
    }

    // Friendly .gitignore check (never modifies .gitignore).
    let gitignore = root.join(".gitignore");
    let has_anneal_ignore = fs::read_to_string(&gitignore)
        .map(|s| {
            s.lines()
                .any(|l| l.trim() == ".anneal" || l.trim() == ".anneal/")
        })
        .unwrap_or(false);
    if !has_anneal_ignore {
        println!("note: add `.anneal/` to `.gitignore` so local build state stays untracked");
    }

    let hints = detect_toolchain_hints(root);
    if !hints.is_empty() {
        if pin_toolchains && !dry_run {
            for hint in &hints {
                println!(
                    "pinning detected toolchain `{} {}` (from {})...",
                    hint.preset, hint.version, hint.source
                );
                toolchain_cmd::add(
                    root,
                    AddOptions {
                        preset: hint.preset.clone(),
                        version: hint.version.clone(),
                        platforms: Vec::new(),
                    },
                )?;
            }
        } else {
            println!("detected toolchain version hints:");
            for hint in &hints {
                println!(
                    "  anneal toolchain add {} {}   # from {}",
                    hint.preset, hint.version, hint.source
                );
            }
            if !pin_toolchains {
                println!("tip: re-run with `anneal init --pin-toolchains` or run the commands above to pin them in anneal.toml");
            }
        }
    }

    if dry_run {
        println!(
            "init (dry-run): would create {created} file(s), skipped {skipped} existing file(s)"
        );
    } else {
        println!("init ok — created {created} file(s), skipped {skipped} existing file(s)");
    }
    Ok(0)
}

fn collect_candidate_dirs(
    root: &Path,
    rel: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<PathBuf>,
) {
    if depth >= max_depth {
        return;
    }
    let dir = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            if s.starts_with('.') || SKIP_DIRS.contains(&s) {
                return None;
            }
            Some(if rel.as_os_str().is_empty() {
                PathBuf::from(s)
            } else {
                rel.join(s)
            })
        })
        .collect();
    children.sort();
    for child in children {
        out.push(child.clone());
        collect_candidate_dirs(root, &child, depth + 1, max_depth, out);
    }
}

fn cargo_target_name(dir: &Path, rel: &Path) -> String {
    if let Ok(text) = fs::read_to_string(dir.join("Cargo.toml")) {
        if let Ok(val) = text.parse::<toml::Value>() {
            if let Some(name) = val
                .get("package")
                .and_then(|p| p.get("name"))
                .and_then(|n| n.as_str())
            {
                return sanitize_target_name(name);
            }
        }
    }
    dir_fallback_name(dir, rel, "workspace")
}

fn pnpm_target_name(dir: &Path, rel: &Path, cargo_present: bool) -> String {
    if let Ok(text) = fs::read_to_string(dir.join("package.json")) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(name) = val.get("name").and_then(|n| n.as_str()) {
                let base = sanitize_target_name(name.rsplit('/').next().unwrap_or(name));
                return if cargo_present {
                    format!("{base}_web")
                } else {
                    base
                };
            }
        }
    }
    if cargo_present {
        "web".to_owned()
    } else {
        dir_fallback_name(dir, rel, "web")
    }
}

fn infer_pnpm_scripts(package_json: &Path) -> String {
    let Ok(text) = fs::read_to_string(package_json) else {
        return String::new();
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
        return String::new();
    };
    let Some(scripts) = val.get("scripts").and_then(|s| s.as_object()) else {
        return String::new();
    };
    let mut out = String::new();
    if scripts.contains_key("test") {
        out.push_str("        \"test\": {\"kind\": \"test\"},\n");
    }
    if scripts.contains_key("build") {
        out.push_str("        \"build\": {\"kind\": \"build\", \"output_dirs\": [\"dist\"]},\n");
    }
    out
}

fn dir_fallback_name(dir: &Path, rel: &Path, default: &str) -> String {
    let candidate = if rel.as_os_str().is_empty() {
        dir.file_name().and_then(|n| n.to_str())
    } else {
        rel.file_name().and_then(|n| n.to_str())
    };
    candidate
        .map(sanitize_target_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn sanitize_target_name(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.is_empty() {
        "target".to_owned()
    } else {
        s
    }
}

fn starter_anneal_toml() -> String {
    "\
# Anneal workspace configuration.
#
# Toolchain resolution order:
#   1. ANNEAL_TOOLCHAIN_MANIFEST (Nix manifest, e.g. under `nix develop`)
#   2. Hash-pinned archive/binary entries below (`anneal toolchain pin ...`)
#   3. Explicit local-only opt-in: `--host-toolchains` or `provider = \"host\"`
#
# Example: pin an archive with `anneal toolchain pin mytool https://... --tool mytool=bin/mytool`

[toolchains]
# Uncomment for quick local-only experimentation without Nix or pinned archives:
# provider = \"host\"
"
    .to_owned()
}
