// `anneal toolchain doctor`: read-only first-use toolchain diagnostics.
//
// Turns provider state (Nix manifest, `anneal.toml`, explicit host opt-in) and
// repository requirements into stable, machine-readable diagnostic codes, each
// with concrete ordered next steps that lead to a provisioned `anneal verify`.
//
// Safety contract (mirrors the rest of `toolchain_cmd`):
// - never executes project scripts or discovered tools (version mismatches are
//   detected from Nix store path names and pinned URLs, not `--version`);
// - never writes files, never touches the network;
// - never enables host toolchains; the host fallback is only ever *suggested*
//   last, marked `local_only_host_trust`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::discover::DiscoveryReport;
use super::plan::{build_status_report, StatusReport};
use super::provider::{ProviderEnvironment, ProviderTier, TOOLCHAIN_MANIFEST_ENV};

const MAX_MANIFEST_READ: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
}

/// What running a suggested step does. Agents can filter on this to stay
/// read-only or to avoid host trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepEffect {
    /// Inspects state only.
    ReadOnly,
    /// Enters or rebuilds the repository's Nix dev shell (`flake.nix`).
    NixShell,
    /// Downloads official checksum manifests and writes SHA-256 pins to `anneal.toml`.
    WritesAnnealToml,
    /// Downloads and SHA-256 verifies pinned archives into the toolchain cache.
    DownloadsVerified,
    /// Changes the current shell environment only.
    ShellEnv,
    /// A manual edit to a tracked file the user reviews.
    ManualEdit,
    /// Runs managed verification.
    Verify,
    /// Trusts whatever is on the host PATH; local-only cache tier, rejected
    /// under `--require-enforced`. Always offered last, never applied.
    LocalOnlyHostTrust,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub run: String,
    pub effect: StepEffect,
    pub why: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    /// True when no error-level diagnostic blocks provisioned verification.
    pub ready: bool,
    pub host_platform: String,
    pub flake: bool,
    pub diagnostics: Vec<Diagnostic>,
    /// De-duplicated ordered steps across all diagnostics: the shortest safe
    /// path from the current state to `anneal verify`. Host trust is excluded.
    pub plan: Vec<Step>,
    pub status: StatusReport,
}

fn step(run: impl Into<String>, effect: StepEffect, why: impl Into<String>) -> Step {
    Step {
        run: run.into(),
        effect,
        why: why.into(),
    }
}

fn nix_steps(flake: bool) -> Vec<Step> {
    if flake {
        vec![step(
            "nix develop --command anneal toolchain doctor",
            StepEffect::NixShell,
            "the repository flake exports ANNEAL_TOOLCHAIN_MANIFEST with store-pinned tools",
        )]
    } else {
        Vec::new()
    }
}

fn host_step() -> Step {
    step(
        "anneal verify --host-toolchains",
        StepEffect::LocalOnlyHostTrust,
        "last resort: trusts host PATH tools, results stay local-only and are rejected under --require-enforced",
    )
}

/// Build the read-only diagnostics report.
pub fn diagnose(
    root: &Path,
    discovery: &DiscoveryReport,
    env: &ProviderEnvironment,
) -> DoctorReport {
    let status = build_status_report(discovery, env);
    let flake = root.join("flake.nix").is_file();
    let mut diags = Vec::new();

    let manifest_broken = diagnose_manifest(env, flake, &mut diags);
    let nix_versions = manifest_tool_versions(env);

    if let Some(err) = &env.anneal_toml_error {
        let code = if env.anneal_toml_is_symlink {
            "anneal_toml_not_regular"
        } else {
            "anneal_toml_invalid"
        };
        diags.push(Diagnostic {
            code,
            severity: Severity::Error,
            toolchain: None,
            message: err.clone(),
            steps: vec![step(
                "anneal toolchain status",
                StepEffect::ReadOnly,
                "fix the reported anneal.toml syntax (or replace the symlink with a regular file), then re-check",
            )],
        });
    }

    let toml_urls = toml_urls(root, &env.host_platform);
    let node_needs_pnpm = discovery
        .toolchains
        .iter()
        .any(|t| t.name == "node" && t.needs_pnpm_in_node);
    let node_has_nix_pnpm = env
        .nix_toolchains
        .get("node")
        .is_some_and(|tools| tools.iter().any(|t| t == "pnpm"));

    for tc in &status.toolchains {
        let res = &tc.resolution;
        let name = tc.name.clone();
        let exact: BTreeSet<String> = tc
            .version_hints
            .iter()
            .filter_map(|h| h.exact_version.clone())
            .collect();
        let hint = (exact.len() == 1)
            .then(|| exact.iter().next().cloned())
            .flatten();
        let ver = hint.clone().unwrap_or_else(|| "<VERSION>".into());
        let pin_step = match tc.preset.as_deref() {
            Some("node") if node_needs_pnpm => step(
                "configure `[toolchains.node]` with both `node` and `pnpm` (or supply via `ANNEAL_TOOLCHAIN_MANIFEST` / `nix develop`)".to_owned(),
                StepEffect::ManualEdit,
                "pnpm_workspace resolves both `node` and `pnpm` from `[toolchains.node]` (the official `node` archive omits `pnpm`; standalone `[toolchains.pnpm]` is for genrule/command_test)",
            ),
            Some(preset) if hint.is_some() => step(
                format!("anneal toolchain sync --apply --provision --only {name}"),
                StepEffect::WritesAnnealToml,
                format!("pins {preset} {ver} (from repository version files) with official SHA-256 checksums, then pre-fetches it"),
            ),
            Some(preset) => step(
                format!("anneal toolchain add {preset} {ver}"),
                StepEffect::WritesAnnealToml,
                format!("pins an exact {preset} release with official SHA-256 checksums; choose the version"),
            ),
            None => step(
                format!("anneal toolchain pin {name} <URL> --sha256 <HEX> --tool {}=bin/{}", tc.required_tools.first().map_or("TOOL", String::as_str), tc.required_tools.first().map_or("TOOL", String::as_str)),
                StepEffect::WritesAnnealToml,
                "no built-in preset: pin a release archive by URL and checksum",
            ),
        };
        let provision_step = step(
            format!("anneal toolchain provision --apply {name}"),
            StepEffect::DownloadsVerified,
            "downloads and SHA-256 verifies the pinned archive into the toolchain cache",
        );

        match res.tier {
            ProviderTier::Missing if tc.required => {
                let mut steps = Vec::new();
                if !manifest_broken {
                    steps.extend(nix_steps(flake));
                }
                steps.push(pin_step.clone());
                if tc.preset.is_some() && hint.is_none() && !(name == "node" && node_needs_pnpm) {
                    steps.push(provision_step.clone());
                }
                steps.push(host_step());
                diags.push(Diagnostic {
                    code: "toolchain_missing",
                    severity: Severity::Error,
                    toolchain: Some(name.clone()),
                    message: format!(
                        "`{name}` is required ({}) but no trusted provider supplies it",
                        tc.evidence.iter().map(|e| e.origin.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
                    ),
                    steps,
                });
            }
            ProviderTier::Missing => {}
            ProviderTier::Nix if !res.satisfied => {
                let mut steps = nix_steps(flake);
                if !(name == "node" && res.missing_tools.iter().any(|t| t == "pnpm")) {
                    steps.push(step(
                        format!("anneal toolchain sync --apply --ignore-nix --only {name}"),
                        StepEffect::WritesAnnealToml,
                        "or pin it in anneal.toml instead (the manifest still wins while set)",
                    ));
                } else {
                    steps.push(step(
                        "add `pnpm` to the `node` entry in `ANNEAL_TOOLCHAIN_MANIFEST` (or configure `[toolchains.node]` with both `node` and `pnpm`)".to_owned(),
                        StepEffect::ManualEdit,
                        "pnpm_workspace resolves both `node` and `pnpm` from the `node` toolchain",
                    ));
                }
                diags.push(Diagnostic {
                    code: "manifest_tools_missing",
                    severity: Severity::Error,
                    toolchain: Some(name.clone()),
                    message: format!(
                        "{TOOLCHAIN_MANIFEST_ENV} declares `{name}` without required tool(s): {}",
                        res.missing_tools.join(", ")
                    ),
                    steps,
                });
            }
            ProviderTier::Invalid => diags.push(Diagnostic {
                code: "toolchain_entry_invalid",
                severity: Severity::Error,
                toolchain: Some(name.clone()),
                message: format!(
                    "[toolchains.{name}] in anneal.toml is invalid: {}",
                    res.detail.clone().unwrap_or_default()
                ),
                steps: match tc.preset.as_deref() {
                    Some(preset) => vec![step(
                        format!("anneal toolchain add {preset} {ver}"),
                        StepEffect::WritesAnnealToml,
                        "rewrites the entry with complete per-platform SHA-256 pins",
                    )],
                    None => vec![pin_step.clone()],
                },
            }),
            ProviderTier::Pinned | ProviderTier::Local
                if res.current_platform_covered == Some(false) =>
            {
                let platform = &env.host_platform;
                diags.push(Diagnostic {
                    code: "platform_uncovered",
                    severity: Severity::Error,
                    toolchain: Some(name.clone()),
                    message: format!("[toolchains.{name}] has no entry for host platform `{platform}`"),
                    steps: vec![match tc.preset.as_deref() {
                        Some(preset) => step(
                            format!("anneal toolchain add {preset} {ver} --platforms {}", platforms_with(&res.platforms, platform)),
                            StepEffect::WritesAnnealToml,
                            "re-pins all platforms including this host",
                        ),
                        None => step(
                            format!("anneal toolchain pin {name} <URL> --platform {platform}"),
                            StepEffect::WritesAnnealToml,
                            "adds this host's archive and checksum",
                        ),
                    }],
                });
            }
            ProviderTier::Pinned | ProviderTier::Local if !res.satisfied => {
                if name == "node" && res.missing_tools.iter().any(|t| t == "pnpm") {
                    let mut steps = nix_steps(flake);
                    steps.push(pin_step.clone());
                    steps.push(host_step());
                    diags.push(Diagnostic {
                        code: "node_missing_pnpm",
                        severity: Severity::Error,
                        toolchain: Some(name.clone()),
                        message: "`[toolchains.node]` in anneal.toml does not declare `pnpm`, which `pnpm_workspace` requires alongside `node` (official Node archives bundle only `node`/`npm`/`npx`)".to_owned(),
                        steps,
                    });
                } else {
                    let code = if res.tier == ProviderTier::Local {
                        "local_root_unusable"
                    } else {
                        "pinned_tools_missing"
                    };
                    diags.push(Diagnostic {
                        code,
                        severity: Severity::Error,
                        toolchain: Some(name.clone()),
                        message: res.detail.clone().unwrap_or_default(),
                        steps: vec![pin_step.clone()],
                    });
                }
            }
            ProviderTier::Pinned if res.cached == Some(false) => diags.push(Diagnostic {
                code: "toolchain_not_provisioned",
                severity: Severity::Info,
                toolchain: Some(name.clone()),
                message: format!("`{name}` is pinned but not yet in the local toolchain cache; first verify downloads it"),
                steps: vec![provision_step.clone()],
            }),
            ProviderTier::Host => diags.push(Diagnostic {
                code: "host_toolchain_trusted",
                severity: Severity::Warning,
                toolchain: Some(name.clone()),
                message: format!("`{name}` comes from host PATH by explicit opt-in; results are local-only"),
                steps: {
                    let mut s = nix_steps(flake);
                    s.push(pin_step.clone());
                    s
                },
            }),
            _ => {}
        }

        // Version mismatch between repository pins and the supplied toolchain.
        if let Some(want) = &hint {
            let supplied_via_node_nix =
                name == "pnpm" && res.tier == ProviderTier::Missing && node_has_nix_pnpm;
            let supplied = match res.tier {
                ProviderTier::Nix => nix_versions.get(&name).cloned(),
                ProviderTier::Missing if supplied_via_node_nix => nix_versions.get("pnpm").cloned(),
                ProviderTier::Pinned => toml_urls.get(&name).and_then(|u| version_in(u, &name)),
                _ => None,
            };
            if let Some(have) = supplied {
                if !same_version(want, &have) {
                    if supplied_via_node_nix {
                        let mut steps = Vec::new();
                        steps.push(step(
                            format!(
                                "align pnpm: package.json requests pnpm@{want}, active `node` toolchain supplies pnpm@{have}; provide a Node toolchain with pnpm@{want} in `flake.nix` / `ANNEAL_TOOLCHAIN_MANIFEST` (or update `packageManager`)"
                            ),
                            StepEffect::ManualEdit,
                            "pnpm_workspace resolves `pnpm` from the `node` toolchain (not standalone `[toolchains.pnpm]`) and offline installs can fail when pnpm tries to switch versions",
                        ));
                        steps.push(step(
                            "anneal doctor",
                            StepEffect::ReadOnly,
                            "re-check workspace and pnpm version readiness after aligning",
                        ));
                        diags.push(Diagnostic {
                            code: "pnpm_version_mismatch",
                            severity: Severity::Warning,
                            toolchain: Some("pnpm".to_owned()),
                            message: format!(
                                "package.json requests pnpm@{want} but the active Nix `node` toolchain supplies pnpm@{have}; offline pnpm install can fail on version switching"
                            ),
                            steps,
                        });
                    } else {
                        let mut steps = Vec::new();
                        if res.tier == ProviderTier::Nix {
                            steps.push(step(
                                format!("align {name}: repository files request {want}, flake.nix supplies {have}; edit one, then re-enter `nix develop`"),
                                StepEffect::ManualEdit,
                                "while ANNEAL_TOOLCHAIN_MANIFEST is set, verify uses the Nix toolchain, not the repository pin",
                            ));
                        } else if let Some(preset) = tc.preset.as_deref() {
                            steps.push(step(
                                format!("anneal toolchain sync --apply --update --only {name}"),
                                StepEffect::WritesAnnealToml,
                                format!("re-pins {preset} {want} to match the repository"),
                            ));
                        }
                        diags.push(Diagnostic {
                            code: "version_mismatch",
                            severity: Severity::Warning,
                            toolchain: Some(name.clone()),
                            message: format!(
                                "repository requests {name} {want} but the {} provider supplies {have}",
                                if res.tier == ProviderTier::Nix {
                                    "Nix"
                                } else {
                                    "anneal.toml"
                                }
                            ),
                            steps,
                        });
                    }
                }
            }
        } else if exact.len() > 1 {
            diags.push(Diagnostic {
                code: "version_hints_conflict",
                severity: Severity::Warning,
                toolchain: Some(name.clone()),
                message: format!(
                    "repository version files disagree on {name}: {}",
                    exact.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
                steps: vec![step(
                    "anneal toolchain status --json".to_owned(),
                    StepEffect::ReadOnly,
                    "lists each version file; make them agree before pinning",
                )],
            });
        } else if exact.is_empty() && name == "node" {
            // Check major-only pins such as `.nvmrc` containing `24` against supplied Node major.
            let majors: BTreeSet<u32> = tc
                .version_hints
                .iter()
                .filter_map(|h| parse_major_only(&h.raw))
                .collect();
            if majors.len() == 1 {
                let want_major = *majors.iter().next().unwrap();
                let supplied = match res.tier {
                    ProviderTier::Nix => nix_versions.get("node").cloned(),
                    ProviderTier::Pinned => {
                        toml_urls.get("node").and_then(|u| version_in(u, "node"))
                    }
                    _ => None,
                };
                if let Some(have) = supplied {
                    if let Some(have_major) =
                        have.split('.').next().and_then(|m| m.parse::<u32>().ok())
                    {
                        if want_major != have_major {
                            let steps = if res.tier == ProviderTier::Nix {
                                vec![step(
                                    format!("align node: repository files request Node {want_major}.x, flake.nix supplies {have}; edit one, then re-enter `nix develop`"),
                                    StepEffect::ManualEdit,
                                    "major Node version drift can break engine checks or native test expectations",
                                )]
                            } else {
                                vec![step(
                                    format!("anneal toolchain add node {want_major}.<MINOR>.<PATCH>"),
                                    StepEffect::WritesAnnealToml,
                                    format!("pin an exact Node {want_major}.x release matching the repository"),
                                )]
                            };
                            diags.push(Diagnostic {
                                code: "version_mismatch",
                                severity: Severity::Warning,
                                toolchain: Some("node".to_owned()),
                                message: format!(
                                    "repository requests node {want_major}.x but the {} provider supplies {have}",
                                    if res.tier == ProviderTier::Nix {
                                        "Nix"
                                    } else {
                                        "anneal.toml"
                                    }
                                ),
                                steps,
                            });
                        }
                    }
                }
            }
        }
    }

    if status.toolchains.iter().all(|t| !t.required) && !status.configured {
        if discovery
            .notes
            .iter()
            .any(|n| n.contains("without uv.lock"))
        {
            diags.push(Diagnostic {
                code: "uv_lock_missing",
                severity: Severity::Info,
                toolchain: Some("uv".to_owned()),
                message: "pyproject.toml detected without uv.lock; python_workspace requires a locked uv project".into(),
                steps: vec![
                    step(
                        "uv lock",
                        StepEffect::ManualEdit,
                        "generate uv.lock with pinned binary wheels, then run `anneal init`",
                    ),
                    step(
                        "anneal plan",
                        StepEffect::ReadOnly,
                        "or get read-only native pytest suggestions without adding BUILD files",
                    ),
                ],
            });
        } else {
            diags.push(Diagnostic {
                code: "no_targets",
                severity: Severity::Info,
                toolchain: None,
                message: "no BUILD targets or native manifests requiring toolchains were found"
                    .into(),
                steps: vec![step(
                    "anneal init --dry-run",
                    StepEffect::ReadOnly,
                    "previews detected starter targets",
                )],
            });
        }
    }

    diags.sort_by_key(|a| a.severity);
    let ready = !diags.iter().any(|d| d.severity == Severity::Error);
    let mut plan: Vec<Step> = Vec::new();
    for d in &diags {
        if d.severity == Severity::Info && d.code != "toolchain_not_provisioned" {
            continue;
        }
        for s in &d.steps {
            if s.effect != StepEffect::LocalOnlyHostTrust && !plan.iter().any(|p| p.run == s.run) {
                plan.push(s.clone());
            }
        }
    }
    if status.configured && status.targets > 0 {
        plan.push(step(
            "anneal verify --full",
            StepEffect::Verify,
            "managed verification with the provisioned toolchains",
        ));
    }

    DoctorReport {
        version: 1,
        ok: true,
        command: "toolchain doctor",
        ready,
        host_platform: env.host_platform.clone(),
        flake,
        diagnostics: diags,
        plan,
        status,
    }
}

fn platforms_with(existing: &[String], host: &str) -> String {
    // Only platforms the official presets can resolve; unknown keys would fail `add`.
    let mut all: BTreeSet<&str> = existing
        .iter()
        .map(String::as_str)
        .filter(|p| super::DEFAULT_PLATFORMS.contains(p))
        .collect();
    all.insert(host);
    all.into_iter().collect::<Vec<_>>().join(",")
}

/// Validate the Nix manifest beyond JSON shape, mirroring the trusted resolver's
/// structural rules (without canonicalising through arbitrary symlinks or
/// executing anything). Returns true when the manifest is set but unusable.
fn diagnose_manifest(env: &ProviderEnvironment, flake: bool, diags: &mut Vec<Diagnostic>) -> bool {
    let Some(path) = &env.nix_manifest_path else {
        return false;
    };
    let regenerate = |why: &str| {
        let mut s = Vec::new();
        if flake {
            s.push(step(
                "exit the current shell, then: nix develop --command anneal toolchain doctor",
                StepEffect::NixShell,
                format!("re-entering the flake shell regenerates the manifest ({why})"),
            ));
        }
        s.push(step(
            format!("unset {TOOLCHAIN_MANIFEST_ENV}"),
            StepEffect::ShellEnv,
            "or stop using the manifest and pin toolchains in anneal.toml instead",
        ));
        s
    };
    if let Some(err) = &env.nix_manifest_error {
        let code = if err.starts_with("reading") {
            "manifest_unreadable"
        } else if err.starts_with("unsupported") {
            "manifest_version_unsupported"
        } else {
            "manifest_invalid"
        };
        diags.push(Diagnostic {
            code,
            severity: Severity::Error,
            toolchain: None,
            message: err.clone(),
            steps: regenerate(
                "the variable points at a missing, garbage-collected or hand-edited file",
            ),
        });
        return true;
    }
    let Some(raw) = read_manifest_value(path) else {
        return false;
    };
    let mut broken = false;
    let Some(tcs) = raw.get("toolchains").and_then(|v| v.as_object()) else {
        return false;
    };
    for (name, entry) in tcs {
        let roots: Option<Vec<PathBuf>> = entry
            .get("read_only_roots")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|r| r.as_str().map(PathBuf::from))
                    .collect()
            });
        let Some(roots) = roots else {
            broken = true;
            diags.push(Diagnostic {
                code: "manifest_entry_invalid",
                severity: Severity::Error,
                toolchain: Some(name.clone()),
                message: format!("{TOOLCHAIN_MANIFEST_ENV} entry `{name}` lacks the required `read_only_roots` array; verify will refuse the whole manifest"),
                steps: regenerate("hand-written manifests must list every /nix/store root a tool needs"),
            });
            continue;
        };
        let Some(tools) = entry.get("tools").and_then(|v| v.as_object()) else {
            continue;
        };
        for (tool, p) in tools {
            let Some(p) = p.as_str().map(PathBuf::from) else {
                continue;
            };
            let problem = if !p.is_absolute() {
                Some((
                    "manifest_tool_not_store",
                    format!("`{tool}` path `{}` is not absolute", p.display()),
                ))
            } else if store_root(&p).is_none() {
                Some((
                    "manifest_tool_not_store",
                    format!("`{tool}` path `{}` is outside /nix/store", p.display()),
                ))
            } else if !p.exists() {
                Some(("manifest_tool_missing", format!("`{tool}` path `{}` does not exist (garbage-collected or built on another machine)", p.display())))
            } else if !store_root(&p).is_some_and(|r| roots.contains(&r)) {
                Some((
                    "manifest_root_unmounted",
                    format!(
                        "`{tool}` lives under `{}`, which is not listed in read_only_roots",
                        store_root(&p).unwrap().display()
                    ),
                ))
            } else {
                None
            };
            if let Some((code, detail)) = problem {
                broken = true;
                diags.push(Diagnostic {
                    code,
                    severity: Severity::Error,
                    toolchain: Some(name.clone()),
                    message: format!("{TOOLCHAIN_MANIFEST_ENV} `{name}`: {detail}"),
                    steps: regenerate("store paths in the manifest must exist on this machine"),
                });
            }
        }
    }
    broken
}

fn read_manifest_value(path: &Path) -> Option<serde_json::Value> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_READ {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn store_root(p: &Path) -> Option<PathBuf> {
    let rest = p.strip_prefix("/nix/store").ok()?;
    let first = rest.components().next()?;
    Some(Path::new("/nix/store").join(first.as_os_str()))
}

const PRIMARY_TOOLS: &[(&str, &[&str])] = &[
    ("rust", &["rustc", "cargo"]),
    ("node", &["node"]),
    ("pnpm", &["pnpm"]),
    ("go", &["go"]),
    ("uv", &["uv"]),
    ("python", &["python3", "python"]),
    ("nickel", &["nickel"]),
];

/// Versions implied by Nix store names (`/nix/store/<hash>-rustc-1.85.0/...`).
fn manifest_tool_versions(env: &ProviderEnvironment) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(raw) = env
        .nix_manifest_path
        .as_deref()
        .and_then(read_manifest_value)
    else {
        return out;
    };
    let Some(tcs) = raw.get("toolchains").and_then(|v| v.as_object()) else {
        return out;
    };
    for (name, tools) in PRIMARY_TOOLS {
        let Some(entry) = tcs.get(*name).and_then(|e| e.get("tools")) else {
            continue;
        };
        for tool in *tools {
            let Some(path) = entry.get(*tool).and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(root) = store_root(Path::new(path)) else {
                continue;
            };
            let base = root.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let pname = base.split_once('-').map_or(base, |(_, rest)| rest);
            if let Some(v) = version_in(pname, name) {
                out.insert((*name).to_owned(), v);
                break;
            }
        }
    }
    // Also extract `pnpm` version supplied inside the `node` toolchain entry
    // (`toolchains.node.tools.pnpm`), where Nix and `pnpm_workspace` actually place it.
    if !out.contains_key("pnpm") {
        if let Some(pnpm_path) = tcs
            .get("node")
            .and_then(|e| e.get("tools"))
            .and_then(|t| t.get("pnpm"))
            .and_then(|v| v.as_str())
        {
            if let Some(v) = store_root(Path::new(pnpm_path)).and_then(|root| {
                let base = root.file_name().and_then(|s| s.to_str()).unwrap_or("");
                let pname = base.split_once('-').map_or(base, |(_, rest)| rest);
                version_in(pname, "pnpm")
            }) {
                out.insert("pnpm".to_owned(), v);
            } else if let Some(v) = pnpm_version_from_package_json(Path::new(pnpm_path)) {
                out.insert("pnpm".to_owned(), v);
            }
        }
    }
    out
}

/// Read-only fallback for non-Nix-store `pnpm` paths in tests or custom manifests:
/// inspects sibling `../package.json` without executing `pnpm`.
fn pnpm_version_from_package_json(pnpm_bin: &Path) -> Option<String> {
    let exe = pnpm_bin.canonicalize().ok()?;
    let bin = exe.parent()?;
    if !bin.ends_with("bin") {
        return None;
    }
    let pkg_path = bin.parent()?.join("package.json");
    let meta = fs::symlink_metadata(&pkg_path).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let val: serde_json::Value = serde_json::from_slice(&fs::read(&pkg_path).ok()?).ok()?;
    if val.get("name").and_then(serde_json::Value::as_str) != Some("pnpm") {
        return None;
    }
    val.get("version")
        .and_then(serde_json::Value::as_str)
        .and_then(super::discover::parse_exact_semver_3)
}

fn parse_major_only(raw: &str) -> Option<u32> {
    let s = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        s.parse::<u32>().ok()
    } else {
        None
    }
}

/// Archive URL in `anneal.toml` effective for the host platform.
fn toml_urls(root: &Path, host: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let path = root.join("anneal.toml");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return out;
    };
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return out;
    }
    let Some(val) = fs::read_to_string(&path)
        .ok()
        .and_then(|t| t.parse::<toml::Value>().ok())
    else {
        return out;
    };
    let Some(tcs) = val.get("toolchains").and_then(|v| v.as_table()) else {
        return out;
    };
    let url_of = |t: &toml::Value| -> Option<String> {
        t.get("url")
            .and_then(|u| u.as_str())
            .map(str::to_owned)
            .or_else(|| {
                t.get("components")?
                    .as_array()?
                    .iter()
                    .filter_map(|c| c.get("url")?.as_str())
                    .find(|u| u.contains("rustc") || u.contains("node") || u.contains("go"))
                    .or_else(|| {
                        t.get("components")?
                            .as_array()?
                            .first()?
                            .get("url")?
                            .as_str()
                    })
                    .map(str::to_owned)
            })
    };
    for (name, entry) in tcs {
        if !entry.is_table() {
            continue;
        }
        let url = entry
            .get("platforms")
            .and_then(|p| p.get(host))
            .and_then(url_of)
            .or_else(|| url_of(entry));
        if let Some(u) = url {
            out.insert(name.clone(), u);
        }
    }
    out
}

/// First `X.Y.Z` that follows `-`, `v`, `@`, `/` or the toolchain name.
fn version_in(s: &str, _name: &str) -> Option<String> {
    let file = s.rsplit('/').next().unwrap_or(s);
    let mut candidates = vec![file, s];
    candidates.dedup();
    for hay in candidates {
        let bytes = hay.as_bytes();
        for i in 0..bytes.len() {
            if !bytes[i].is_ascii_digit() {
                continue;
            }
            let prev_ok = i == 0 || matches!(bytes[i - 1], b'-' | b'v' | b'@' | b'/' | b'o');
            if !prev_ok || (i > 0 && bytes[i - 1].is_ascii_digit()) {
                continue;
            }
            let tail = &hay[i..];
            let end = tail
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(tail.len());
            let v = tail[..end].trim_end_matches('.');
            let parts: Vec<&str> = v.split('.').collect();
            if parts.len() >= 2 && parts.len() <= 3 && parts.iter().all(|p| !p.is_empty()) {
                return Some(v.to_owned());
            }
        }
    }
    None
}

/// `1.85` matches `1.85.0`; otherwise compare exactly.
fn same_version(want: &str, have: &str) -> bool {
    let norm = |v: &str| {
        let mut p: Vec<&str> = v.split('.').collect();
        while p.len() < 3 {
            p.push("0");
        }
        p.join(".")
    };
    norm(want) == norm(have)
}

pub fn format_doctor_human(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "toolchains  {}  (host {}{})",
        if report.ready { "ready" } else { "not ready" },
        report.host_platform,
        if report.flake {
            ", flake.nix present"
        } else {
            ""
        }
    );
    for d in &report.diagnostics {
        let tag = match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
        };
        let _ = writeln!(out, "{tag}[{}]: {}", d.code, d.message);
    }
    if !report.plan.is_empty() {
        let _ = writeln!(out, "\nnext steps (safe, in order):");
        for (i, s) in report.plan.iter().enumerate() {
            let _ = writeln!(out, "  {}. {}\n     {}", i + 1, s.run, s.why);
        }
    }
    if report.diagnostics.iter().any(|d| {
        d.steps
            .iter()
            .any(|s| s.effect == StepEffect::LocalOnlyHostTrust)
    }) {
        let _ = writeln!(
            out,
            "\nlast resort (local-only, never automatic): anneal verify --host-toolchains"
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_from_store_names_and_urls() {
        assert_eq!(
            version_in("rustc-1.85.0", "rust").as_deref(),
            Some("1.85.0")
        );
        assert_eq!(
            version_in("rust-default-1.86.0", "rust").as_deref(),
            Some("1.86.0")
        );
        assert_eq!(
            version_in("nodejs-22.14.0", "node").as_deref(),
            Some("22.14.0")
        );
        assert_eq!(
            version_in(
                "https://nodejs.org/dist/v22.14.0/node-v22.14.0-darwin-arm64.tar.gz",
                "node"
            )
            .as_deref(),
            Some("22.14.0")
        );
        assert_eq!(
            version_in("https://go.dev/dl/go1.24.1.darwin-arm64.tar.gz", "go").as_deref(),
            Some("1.24.1")
        );
        assert_eq!(
            version_in(
                "https://static.rust-lang.org/dist/rustc-1.85.0-aarch64-apple-darwin.tar.xz",
                "rust"
            )
            .as_deref(),
            Some("1.85.0")
        );
        assert!(same_version("1.85", "1.85.0"));
        assert!(!same_version("1.85.0", "1.86.0"));
        assert_eq!(
            store_root(Path::new("/nix/store/abc-x/bin/y")),
            Some(PathBuf::from("/nix/store/abc-x"))
        );
        assert_eq!(store_root(Path::new("/usr/bin/cc")), None);
    }
}
