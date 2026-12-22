use super::*;
use crate::workspace::parse_exact_semver;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedToolchain {
    pub preset: String,
    pub version: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainConflict {
    pub preset: String,
    pub versions: Vec<String>,
    pub sources: Vec<String>,
}

pub(crate) fn detect_toolchain_hints_detailed(
    root: &Path,
    candidate_dirs: &[PathBuf],
) -> (Vec<DetectedToolchain>, Vec<ToolchainConflict>) {
    // Collect every candidate hint across root and nested directories, sorted by depth then path.
    let mut ordered_dirs: Vec<&PathBuf> = candidate_dirs.iter().collect();
    ordered_dirs.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });

    let mut all_found: Vec<DetectedToolchain> = Vec::new();
    let mut pnpm_ws_roots: Vec<PathBuf> = Vec::new();
    for rel in ordered_dirs {
        let dir = if rel.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let has_pnpm_lock = is_regular_file(&dir.join("pnpm-lock.yaml"));
        let has_pnpm_ws = is_regular_file(&dir.join("pnpm-workspace.yaml"));
        if is_regular_file(&dir.join("package.json")) && (has_pnpm_lock || has_pnpm_ws) {
            pnpm_ws_roots.push(rel.clone());
        }
        if is_non_workspace_hint_dir(rel) {
            continue;
        }
        let src_path = |file: &str| {
            if rel.as_os_str().is_empty() {
                file.to_owned()
            } else {
                format!("{}/{file}", display_rel(rel))
            }
        };

        // Rust: `rust-toolchain.toml` or `rust-toolchain`
        if is_regular_file(&dir.join("rust-toolchain.toml")) {
            if let Ok(text) = fs::read_to_string(dir.join("rust-toolchain.toml")) {
                if let Ok(val) = text.parse::<toml::Value>() {
                    if let Some(ch) = val
                        .get("toolchain")
                        .and_then(|t| t.get("channel"))
                        .and_then(|c| c.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        all_found.push(DetectedToolchain {
                            preset: "rust".to_owned(),
                            version: ch.to_owned(),
                            source: src_path("rust-toolchain.toml"),
                        });
                    }
                }
            }
        } else if is_regular_file(&dir.join("rust-toolchain")) {
            if let Ok(text) = fs::read_to_string(dir.join("rust-toolchain")) {
                if let Some(ch) = text.lines().next().map(str::trim).filter(|s| !s.is_empty()) {
                    all_found.push(DetectedToolchain {
                        preset: "rust".to_owned(),
                        version: ch.to_owned(),
                        source: src_path("rust-toolchain"),
                    });
                }
            }
        }

        // Node: `.node-version` or `.nvmrc`
        for file in [".node-version", ".nvmrc"] {
            if is_regular_file(&dir.join(file)) {
                if let Ok(text) = fs::read_to_string(dir.join(file)) {
                    if let Some(raw) = text.lines().next().map(str::trim).filter(|s| !s.is_empty())
                    {
                        let ver = raw.strip_prefix('v').unwrap_or(raw);
                        if ver.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                            all_found.push(DetectedToolchain {
                                preset: "node".to_owned(),
                                version: ver.to_owned(),
                                source: src_path(file),
                            });
                            break;
                        }
                    }
                }
            }
        }

        // pnpm: `package.json` `"packageManager": "pnpm@10.6.0"`
        // Skip nested member/docs/example package.json when an enclosing pnpm
        // workspace root already owns the workspace.
        let under_ancestor_pnpm_ws = pnpm_ws_roots
            .iter()
            .any(|anc| anc != rel && (anc.as_os_str().is_empty() || rel.starts_with(anc)));
        if !under_ancestor_pnpm_ws && is_regular_file(&dir.join("package.json")) {
            if let Ok(text) = fs::read_to_string(dir.join("package.json")) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(pm) = val.get("packageManager").and_then(|v| v.as_str()) {
                        if let Some(ver) = pm.strip_prefix("pnpm@") {
                            let clean = ver.split('+').next().unwrap_or(ver).trim();
                            if !clean.is_empty() {
                                all_found.push(DetectedToolchain {
                                    preset: "pnpm".to_owned(),
                                    version: clean.to_owned(),
                                    source: src_path("package.json"),
                                });
                            }
                        }
                    }
                }
            }
        }

        // uv: exact version pin in `pyproject.toml`
        if is_regular_file(&dir.join("pyproject.toml")) {
            if let Ok(text) = fs::read_to_string(dir.join("pyproject.toml")) {
                if let Ok(val) = text.parse::<toml::Value>() {
                    if let Some(req) = val
                        .get("tool")
                        .and_then(|t| t.get("uv"))
                        .and_then(|u| u.get("required-version"))
                        .and_then(|v| v.as_str())
                    {
                        if let Some(ver) = parse_exact_semver(req) {
                            all_found.push(DetectedToolchain {
                                preset: "uv".to_owned(),
                                version: ver,
                                source: src_path("pyproject.toml"),
                            });
                        }
                    }
                }
            }
        }

        // Go: `go.mod` `go 1.24.1`
        if is_regular_file(&dir.join("go.mod")) {
            if let Ok(text) = fs::read_to_string(dir.join("go.mod")) {
                for line in text.lines() {
                    let trimmed = line.trim();
                    if let Some(rest) = trimmed.strip_prefix("go ") {
                        let ver = rest.trim();
                        if ver.split('.').count() >= 3 {
                            all_found.push(DetectedToolchain {
                                preset: "go".to_owned(),
                                version: ver.to_owned(),
                                source: src_path("go.mod"),
                            });
                        }
                        break;
                    }
                }
            }
        }

        // asdf / mise `.tool-versions`
        if is_regular_file(&dir.join(".tool-versions")) {
            if let Ok(text) = fs::read_to_string(dir.join(".tool-versions")) {
                for line in text.lines() {
                    let cleaned = line.split('#').next().unwrap_or("").trim();
                    let mut parts = cleaned.split_whitespace();
                    let (Some(tool), Some(ver)) = (parts.next(), parts.next()) else {
                        continue;
                    };
                    let preset = match tool {
                        "rust" => "rust",
                        "nodejs" | "node" => "node",
                        "pnpm" => "pnpm",
                        "uv" => "uv",
                        "golang" | "go" => "go",
                        _ => continue,
                    };
                    let ver = ver.strip_prefix('v').unwrap_or(ver);
                    if ver.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                        all_found.push(DetectedToolchain {
                            preset: preset.to_owned(),
                            version: ver.to_owned(),
                            source: src_path(".tool-versions"),
                        });
                    }
                }
            }
        }
    }

    // Deduplicate by preset (preferring shallowest source) and surface version conflicts.
    let mut chosen: Vec<DetectedToolchain> = Vec::new();
    let mut versions_by_preset: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for hint in all_found {
        let entry = versions_by_preset.entry(hint.preset.clone()).or_default();
        if entry.is_empty() {
            chosen.push(hint.clone());
        }
        if !entry.iter().any(|(v, _)| v == &hint.version) {
            entry.push((hint.version, hint.source));
        }
    }

    let mut conflicts = Vec::new();
    for (preset, pairs) in versions_by_preset {
        if pairs.len() > 1 {
            conflicts.push(ToolchainConflict {
                preset,
                versions: pairs.iter().map(|(v, _)| v.clone()).collect(),
                sources: pairs.iter().map(|(_, s)| s.clone()).collect(),
            });
        }
    }

    (chosen, conflicts)
}

fn is_non_workspace_hint_dir(rel: &Path) -> bool {
    const SKIP: &[&str] = &[
        "test",
        "tests",
        "fixtures",
        "fixture",
        "testdata",
        "benches",
        "bench",
        "benchmarks",
        "snapshots",
        "snapshot",
        "samples",
        "__fixtures__",
        "__tests__",
    ];
    rel.components().any(|comp| {
        if let Component::Normal(seg) = comp {
            seg.to_str()
                .is_some_and(|s| SKIP.iter().any(|d| s.eq_ignore_ascii_case(d)))
        } else {
            false
        }
    })
}
