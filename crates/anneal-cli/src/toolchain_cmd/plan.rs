// Planning, status, and reporting models for `anneal toolchain status`,
// `anneal toolchain sync`, and `anneal toolchain provision`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::Serialize;

use super::discover::{DiscoveredToolchain, DiscoveryReport, VersionHint};
use super::provider::{
    ProviderEnvironment, ProviderTier, ProvisionedToolchain, ResolutionState, TomlEntryKind,
};

#[derive(Debug, Clone, Serialize)]
pub struct ProviderSummary {
    pub host_platform: String,
    pub toolchain_cache_dir: String,
    pub nix_manifest_set: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_manifest_path: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub nix_toolchains: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nix_manifest_error: Option<String>,
    pub anneal_toml_exists: bool,
    pub anneal_toml_is_symlink: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anneal_toml_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toml_provider: Option<String>,
    pub toml_toolchains: Vec<String>,
    pub explicit_host_opt_in: bool,
}

impl ProviderSummary {
    pub fn from_env(env: &ProviderEnvironment) -> Self {
        Self {
            host_platform: env.host_platform.clone(),
            toolchain_cache_dir: env.toolchain_cache_dir.display().to_string(),
            nix_manifest_set: env.nix_manifest_path.is_some(),
            nix_manifest_path: env
                .nix_manifest_path
                .as_ref()
                .map(|p| p.display().to_string()),
            nix_toolchains: env.nix_toolchains.keys().cloned().collect(),
            nix_manifest_error: env.nix_manifest_error.clone(),
            anneal_toml_exists: env.anneal_toml_exists,
            anneal_toml_is_symlink: env.anneal_toml_is_symlink,
            anneal_toml_error: env.anneal_toml_error.clone(),
            toml_provider: env.toml_provider.clone(),
            toml_toolchains: env.toml_entries.keys().cloned().collect(),
            explicit_host_opt_in: env.explicit_host_enabled(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusToolchainEntry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    pub required: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required_tools: Vec<String>,
    pub resolution: ResolutionState,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub version_hints: Vec<VersionHint>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<super::discover::RequirementEvidence>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    pub configured: bool,
    pub targets: usize,
    pub scanned_dirs: usize,
    pub scan_truncated: bool,
    pub providers: ProviderSummary,
    pub toolchains: Vec<StatusToolchainEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

pub fn build_status_report(discovery: &DiscoveryReport, env: &ProviderEnvironment) -> StatusReport {
    let mut by_name: BTreeMap<String, StatusToolchainEntry> = BTreeMap::new();
    let mut notes = discovery.notes.clone();

    if let Some(err) = &env.nix_manifest_error {
        notes.push(err.clone());
    }
    if let Some(err) = &env.anneal_toml_error {
        notes.push(err.clone());
    }
    if env.explicit_host_enabled() {
        notes.push(
        "explicit host toolchain opt-in is active; host-probed toolchains are capped at CacheTier::Local and rejected under --require-enforced"
            .to_owned(),
    );
    }

    let mut saw_pnpm_in_node = false;
    for tc in &discovery.toolchains {
        if tc.needs_pnpm_in_node {
            saw_pnpm_in_node = true;
        }
        let resolution = env.resolution_for(&tc.name, &tc.required_tools);
        by_name.insert(
            tc.name.clone(),
            StatusToolchainEntry {
                name: tc.name.clone(),
                preset: tc.preset.clone(),
                required: tc.required,
                required_tools: tc.required_tools.clone(),
                resolution,
                version_hints: tc.version_hints.clone(),
                evidence: tc.evidence.clone(),
            },
        );
    }

    // Also include any toolchains declared in anneal.toml that were not discovered
    // from BUILD/manifests (e.g. custom tools or manually pinned entries).
    for name in env.toml_entries.keys() {
        if !by_name.contains_key(name) {
            let resolution = env.resolution_for(name, &[]);
            by_name.insert(
                name.clone(),
                StatusToolchainEntry {
                    name: name.clone(),
                    preset: super::discover::supported_preset_for(name).map(str::to_owned),
                    required: false,
                    required_tools: Vec::new(),
                    resolution,
                    version_hints: Vec::new(),
                    evidence: Vec::new(),
                },
            );
        }
    }

    if saw_pnpm_in_node {
        notes.push(
        "`pnpm_workspace` resolves both `node` and `pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.node]` declaring `pnpm`); standalone `[toolchains.pnpm]` is for `genrule`/`command_test` targets"
            .to_owned(),
    );
    }

    StatusReport {
        version: 1,
        ok: true,
        command: "toolchain status",
        configured: discovery.configured,
        targets: discovery.targets,
        scanned_dirs: discovery.scanned_dirs,
        scan_truncated: discovery.scan_truncated,
        providers: ProviderSummary::from_env(env),
        toolchains: by_name.into_values().collect(),
        notes,
    }
}

pub fn format_status_human(report: &StatusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "host platform   {}", report.providers.host_platform);
    let _ = writeln!(
        out,
        "toolchain cache {}",
        report.providers.toolchain_cache_dir
    );
    if let Some(path) = &report.providers.nix_manifest_path {
        let _ = writeln!(
            out,
            "nix manifest    {} ({} toolchain(s))",
            path,
            report.providers.nix_toolchains.len()
        );
    } else {
        let _ = writeln!(out, "nix manifest    not set");
    }
    let toml_desc = if report.providers.anneal_toml_is_symlink {
        "symlink (refused for writes)".to_owned()
    } else if report.providers.anneal_toml_exists {
        let prov = report
            .providers
            .toml_provider
            .as_deref()
            .unwrap_or("pinned");
        format!(
            "present (provider={prov}, {} toolchain(s))",
            report.providers.toml_toolchains.len()
        )
    } else {
        "not present".to_owned()
    };
    let _ = writeln!(out, "anneal.toml     {toml_desc}");
    let _ = writeln!(
        out,
        "workspace       {} target(s), {} scanned dir(s)",
        report.targets, report.scanned_dirs
    );

    if report.toolchains.is_empty() {
        let _ = writeln!(out, "\nNo toolchains discovered or configured.");
    } else {
        let _ = writeln!(out, "\nToolchains:");
        for tc in &report.toolchains {
            let tier = tier_label(tc.resolution.tier);
            let req = if tc.required {
                "required"
            } else {
                "configured/hint"
            };
            let cache_suffix = match tc.resolution.cached {
                Some(true) if tc.resolution.tier == ProviderTier::Pinned => " [cached]",
                Some(false) if tc.resolution.tier == ProviderTier::Pinned => " [not cached]",
                _ => "",
            };
            let _ = writeln!(out, "  {:<12} {:<8} ({req}){cache_suffix}", tc.name, tier);
            if let Some(detail) = &tc.resolution.detail {
                let _ = writeln!(out, "    status: {detail}");
            }
            if !tc.required_tools.is_empty() {
                let _ = writeln!(out, "    tools:  {}", tc.required_tools.join(", "));
            }
            for hint in &tc.version_hints {
                let kind = if hint.exact { "exact" } else { "floating" };
                let _ = writeln!(
                    out,
                    "    hint:   {} ({kind}, from {})",
                    hint.raw, hint.source
                );
            }
            for ev in tc.evidence.iter().take(3) {
                let _ = writeln!(out, "    from:   {} ({})", ev.origin, ev.detail);
            }
            if tc.evidence.len() > 3 {
                let _ = writeln!(out, "    from:   ... and {} more", tc.evidence.len() - 3);
            }
        }
    }

    for note in &report.notes {
        let _ = writeln!(out, "note: {note}");
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlannedPin {
    pub name: String,
    pub preset: String,
    pub version: String,
    pub sources: Vec<String>,
    pub platforms: Vec<String>,
    pub replaces_existing: bool,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedToolchain {
    pub name: String,
    pub tier: ProviderTier,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManualToolchain {
    pub name: String,
    pub code: &'static str,
    pub reason: String,
    pub suggestion: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncReport {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    pub mode: &'static str,
    pub applied: bool,
    pub platforms: Vec<String>,
    pub providers: ProviderSummary,
    pub plan: Vec<PlannedPin>,
    pub pinned: Vec<AppliedPin>,
    pub skipped: Vec<SkippedToolchain>,
    pub manual: Vec<ManualToolchain>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub provisioned: Vec<ProvisionedToolchain>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppliedPin {
    pub name: String,
    pub preset: String,
    pub version: String,
    pub platforms: Vec<String>,
}

pub struct SyncPlanOptions<'a> {
    pub platforms: &'a [String],
    pub only: &'a [String],
    pub update: bool,
    pub ignore_nix: bool,
}

/// Build a deterministic, non-destructive adoption plan without making network
/// requests or modifying any files.
pub fn build_sync_plan(
    discovery: &DiscoveryReport,
    env: &ProviderEnvironment,
    opts: &SyncPlanOptions<'_>,
) -> Result<SyncReport, String> {
    let only_set: BTreeSet<String> = opts
        .only
        .iter()
        .map(|s| normalize_toolchain_filter(s))
        .collect();

    let discovered_names: BTreeSet<&str> = discovery
        .toolchains
        .iter()
        .map(|t| t.name.as_str())
        .collect();

    if !only_set.is_empty() {
        let unknown: Vec<&str> = only_set
            .iter()
            .map(String::as_str)
            .filter(|name| !discovered_names.contains(name))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
            "--only requested toolchain(s) not discovered in this repository: {} (discovered: {})",
            unknown.join(", "),
            if discovered_names.is_empty() {
                "none".to_owned()
            } else {
                discovered_names.into_iter().collect::<Vec<_>>().join(", ")
            }
        ));
        }
    }

    let mut plan = Vec::new();
    let mut skipped = Vec::new();
    let mut manual = Vec::new();
    let mut notes = discovery.notes.clone();

    if let Some(err) = &env.nix_manifest_error {
        notes.push(err.clone());
    }
    if let Some(err) = &env.anneal_toml_error {
        notes.push(err.clone());
    }

    let mut nix_hidden_pinnable = 0usize;
    let mut saw_pnpm_in_node = false;

    for tc in &discovery.toolchains {
        if !only_set.is_empty() && !only_set.contains(&tc.name) {
            continue;
        }
        if tc.needs_pnpm_in_node {
            saw_pnpm_in_node = true;
        }
        let resolution = env.resolution_for(&tc.name, &tc.required_tools);

        // 1. Check Tier 1 (Nix manifest) unless --ignore-nix is passed.
        if !opts.ignore_nix && resolution.tier == ProviderTier::Nix && resolution.satisfied {
            if tc.preset.is_some() && unique_exact_version(tc).is_some() {
                nix_hidden_pinnable += 1;
            }
            skipped.push(SkippedToolchain {
                name: tc.name.clone(),
                tier: ProviderTier::Nix,
                reason: "already satisfied by ANNEAL_TOOLCHAIN_MANIFEST".to_owned(),
                hint: if tc.preset.is_some() && unique_exact_version(tc).is_some() {
                    Some(
                        "pass --ignore-nix to also pin in anneal.toml for non-Nix checkouts"
                            .to_owned(),
                    )
                } else {
                    None
                },
            });
            continue;
        }

        // 2. Check existing Tier 2 (anneal.toml) entry — preserve non-destructively unless --update.
        if let Some(existing) = env.toml_entries.get(&tc.name) {
            if !opts.update {
                let tier = match existing.kind {
                    TomlEntryKind::PinnedArchive | TomlEntryKind::PinnedComponents => {
                        ProviderTier::Pinned
                    }
                    TomlEntryKind::LocalRoot => ProviderTier::Local,
                    TomlEntryKind::Invalid => ProviderTier::Invalid,
                };
                if tier == ProviderTier::Invalid {
                    manual.push(ManualToolchain {
                    name: tc.name.clone(),
                    code: "invalid_toml_entry",
                    reason: existing
                        .error
                        .clone()
                        .unwrap_or_else(|| "invalid anneal.toml entry".to_owned()),
                    suggestion: format!(
                        "fix `[toolchains.{}]` in anneal.toml or pass `--update` with an exact version pin",
                        tc.name
                    ),
                    sources: vec!["anneal.toml".to_owned()],
                });
                } else {
                    let hint = if !existing.current_platform_covered {
                        Some(format!(
                            "host platform `{}` is not covered; pass --update to re-pin platforms",
                            env.host_platform
                        ))
                    } else if !resolution.missing_tools.is_empty() {
                        Some(format!(
                            "missing required tool(s) in `[toolchains.{}]`: {}",
                            tc.name,
                            resolution.missing_tools.join(", ")
                        ))
                    } else {
                        Some("preserved non-destructively; pass --update to replace".to_owned())
                    };
                    skipped.push(SkippedToolchain {
                        name: tc.name.clone(),
                        tier,
                        reason: "already configured in anneal.toml".to_owned(),
                        hint,
                    });
                }
                continue;
            }
        }

        // 3. Evaluate whether this toolchain can be safely auto-pinned via an
        //    existing supported upstream checksum-manifest provider.
        let Some(preset) = tc.preset.as_deref() else {
            let suggestion = if tc.name == "python" {
                "supply `python` via `ANNEAL_TOOLCHAIN_MANIFEST` (Nix), or configure `[toolchains.python]` with `root = ...` / `anneal toolchain pin python <url> --sha256 <HEX> --tool python3=bin/python3`".to_owned()
            } else {
                format!(
                "supply `{}` via `ANNEAL_TOOLCHAIN_MANIFEST` (Nix), or pin with `anneal toolchain pin {} <url> --sha256 <HEX> --tool {}=bin/{}`",
                tc.name, tc.name, tc.name, tc.name
            )
            };
            manual.push(ManualToolchain {
                name: tc.name.clone(),
                code: "no_builtin_preset",
                reason: format!(
                    "no built-in upstream release preset for `{}`; refusing speculative downloads",
                    tc.name
                ),
                suggestion,
                sources: collect_sources(tc),
            });
            continue;
        };

        let exact_versions: BTreeMap<String, Vec<String>> = {
            let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for h in &tc.version_hints {
                if let Some(ver) = &h.exact_version {
                    m.entry(ver.clone()).or_default().push(h.source.clone());
                }
            }
            m
        };

        if exact_versions.len() > 1 {
            let details: Vec<String> = exact_versions
                .iter()
                .map(|(v, srcs)| format!("{v} ({})", srcs.join(", ")))
                .collect();
            manual.push(ManualToolchain {
                name: tc.name.clone(),
                code: "conflicting_versions",
                reason: format!(
                    "conflicting exact version pins discovered: {}",
                    details.join("; ")
                ),
                suggestion: format!(
                    "choose one version explicitly with `anneal toolchain add {preset} <version>`"
                ),
                sources: exact_versions.into_values().flatten().collect(),
            });
            continue;
        }

        if let Some((version, sources)) = exact_versions.into_iter().next() {
            let replaces_existing = env.toml_entries.contains_key(&tc.name);
            let plat_flag = if opts.platforms.is_empty() {
                String::new()
            } else {
                format!(" --platforms {}", opts.platforms.join(","))
            };
            let command = format!("anneal toolchain add {preset} {version}{plat_flag}");
            plan.push(PlannedPin {
                name: tc.name.clone(),
                preset: preset.to_owned(),
                version,
                sources,
                platforms: opts.platforms.to_vec(),
                replaces_existing,
                command,
            });
        } else if !tc.version_hints.is_empty() {
            let floating: Vec<String> = tc
                .version_hints
                .iter()
                .map(|h| format!("`{}` ({})", h.raw, h.source))
                .collect();
            manual.push(ManualToolchain {
            name: tc.name.clone(),
            code: "floating_version",
            reason: format!(
                "only floating or non-exact version pin(s) found: {}; exact X.Y.Z semver is required",
                floating.join(", ")
            ),
            suggestion: format!(
                "pin an exact version with `anneal toolchain add {preset} <X.Y.Z>`"
            ),
            sources: tc.version_hints.iter().map(|h| h.source.clone()).collect(),
        });
        } else {
            manual.push(ManualToolchain {
            name: tc.name.clone(),
            code: "missing_version_hint",
            reason: format!(
                "required by repository manifests/targets, but no version pin file was found for `{}`",
                tc.name
            ),
            suggestion: format!(
                "pin an exact version with `anneal toolchain add {preset} <X.Y.Z>`"
            ),
            sources: collect_sources(tc),
        });
        }
    }

    if nix_hidden_pinnable > 0 && !opts.ignore_nix {
        notes.push(format!(
        "{nix_hidden_pinnable} toolchain(s) are currently satisfied by ANNEAL_TOOLCHAIN_MANIFEST; pass --ignore-nix to also pin them in anneal.toml for non-Nix checkouts"
    ));
    }
    if saw_pnpm_in_node {
        notes.push(
        "`pnpm_workspace` currently resolves both `node` and `pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.node]` declaring `pnpm`); standalone `[toolchains.pnpm]` targets `genrule`/`command_test`"
            .to_owned(),
    );
    }
    if env.explicit_host_enabled() && !plan.is_empty() {
        notes.push(
        "explicit host fallback is currently active; once all required toolchains are pinned, remove `provider = \"host\"` from anneal.toml (or unset ANNEAL_HOST_TOOLCHAINS) for portable cache keys"
            .to_owned(),
    );
    }

    Ok(SyncReport {
        version: 1,
        ok: true,
        command: "toolchain sync",
        mode: "plan",
        applied: false,
        platforms: opts.platforms.to_vec(),
        providers: ProviderSummary::from_env(env),
        plan,
        pinned: Vec::new(),
        skipped,
        manual,
        provisioned: Vec::new(),
        notes,
    })
}

pub fn format_sync_human(report: &SyncReport) -> String {
    let mut out = String::new();
    let header = if report.applied {
        "toolchain sync (applied)"
    } else {
        "toolchain sync (dry-run plan; no network requests or file writes)"
    };
    let _ = writeln!(out, "{header}");
    let _ = writeln!(out, "platforms: {}", report.platforms.join(", "));

    if report.applied {
        if !report.pinned.is_empty() {
            let _ = writeln!(out, "\nPinned in anneal.toml:");
            for p in &report.pinned {
                let _ = writeln!(
                    out,
                    "  + {} ({}) [{}]",
                    p.name,
                    p.version,
                    p.platforms.join(", ")
                );
            }
        } else {
            let _ = writeln!(out, "\nNo anneal.toml changes were needed.");
        }
    } else if !report.plan.is_empty() {
        let _ = writeln!(out, "\nPlanned pins:");
        for item in &report.plan {
            let action = if item.replaces_existing {
                "update"
            } else {
                "pin"
            };
            let _ = writeln!(
                out,
                "  {action:<6} {} {}  (from {})",
                item.name,
                item.version,
                item.sources.join(", ")
            );
            let _ = writeln!(out, "         -> {}", item.command);
        }
    } else {
        let _ = writeln!(out, "\nNo automatic pins planned.");
    }

    if !report.provisioned.is_empty() {
        let _ = writeln!(out, "\nProvisioned in local cache:");
        for p in &report.provisioned {
            let state = if p.already_cached {
                "cached"
            } else {
                "provisioned"
            };
            let _ = writeln!(out, "  * {} ({state})  identity={}", p.name, p.identity);
        }
    }

    if !report.skipped.is_empty() {
        let _ = writeln!(out, "\nAlready satisfied / preserved:");
        for s in &report.skipped {
            let _ = writeln!(
                out,
                "  = {:<12} [{}] {}",
                s.name,
                tier_label(s.tier),
                s.reason
            );
            if let Some(hint) = &s.hint {
                let _ = writeln!(out, "    hint: {hint}");
            }
        }
    }

    if !report.manual.is_empty() {
        let _ = writeln!(out, "\nManual action required:");
        for m in &report.manual {
            let _ = writeln!(out, "  ! {:<12} [{}] {}", m.name, m.code, m.reason);
            let _ = writeln!(out, "    next: {}", m.suggestion);
        }
    }

    for note in &report.notes {
        let _ = writeln!(out, "note: {note}");
    }

    if !report.applied && !report.plan.is_empty() {
        let _ = writeln!(
        out,
        "\nRun `anneal toolchain sync --apply` to resolve official checksum manifests and write anneal.toml."
    );
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvisionItemStatus {
    NixReady,
    LocalReady,
    LocalMissing,
    Cached,
    NeedsDownload,
    UnsupportedPlatform,
    Invalid,
    NotConfigured,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProvisionPlanItem {
    pub name: String,
    pub tier: ProviderTier,
    pub status: ProvisionItemStatus,
    pub downloads: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_dir: Option<String>,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProvisionReport {
    pub version: u32,
    pub ok: bool,
    pub command: &'static str,
    pub mode: &'static str,
    pub applied: bool,
    pub host_platform: String,
    pub toolchain_cache_dir: String,
    pub items: Vec<ProvisionPlanItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub provisioned: Vec<ProvisionedToolchain>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

pub fn build_provision_plan(
    env: &ProviderEnvironment,
    requested_names: &[String],
) -> Result<ProvisionReport, String> {
    if let Some(err) = &env.anneal_toml_error {
        return Err(err.clone());
    }
    if let Some(err) = &env.nix_manifest_error {
        return Err(err.clone());
    }

    let names: Vec<String> = if requested_names.is_empty() {
        env.toml_entries.keys().cloned().collect()
    } else {
        let mut unique = BTreeSet::new();
        for name in requested_names {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err("toolchain name must not be empty".to_owned());
            }
            unique.insert(trimmed.to_owned());
        }
        unique.into_iter().collect()
    };

    let mut items = Vec::new();
    let mut notes = Vec::new();
    if names.is_empty() {
        notes.push(
        "no `[toolchains.<name>]` entries configured in anneal.toml; run `anneal toolchain sync` to plan pins"
            .to_owned(),
    );
    }

    for name in names {
        if env.nix_toolchains.contains_key(&name) {
            items.push(ProvisionPlanItem {
                name,
                tier: ProviderTier::Nix,
                status: ProvisionItemStatus::NixReady,
                downloads: 0,
                cache_dir: None,
                detail: "supplied by ANNEAL_TOOLCHAIN_MANIFEST (no download needed)".to_owned(),
            });
            continue;
        }
        let Some(entry) = env.toml_entries.get(&name) else {
            items.push(ProvisionPlanItem {
            name: name.clone(),
            tier: ProviderTier::Missing,
            status: ProvisionItemStatus::NotConfigured,
            downloads: 0,
            cache_dir: None,
            detail: "not configured in ANNEAL_TOOLCHAIN_MANIFEST or anneal.toml (implicit host fallback is never used)".to_owned(),
        });
            continue;
        };

        if let Some(err) = &entry.error {
            items.push(ProvisionPlanItem {
                name,
                tier: ProviderTier::Invalid,
                status: ProvisionItemStatus::Invalid,
                downloads: 0,
                cache_dir: None,
                detail: err.clone(),
            });
            continue;
        }

        if !entry.current_platform_covered {
            items.push(ProvisionPlanItem {
                name,
                tier: ProviderTier::Pinned,
                status: ProvisionItemStatus::UnsupportedPlatform,
                downloads: 0,
                cache_dir: None,
                detail: format!(
                    "pinned for [{}], which does not include host platform `{}`",
                    entry.platforms.join(", "),
                    env.host_platform
                ),
            });
            continue;
        }

        match entry.kind {
            TomlEntryKind::LocalRoot => {
                let (status, detail) = if entry.local_root_exists {
                    (
                        ProvisionItemStatus::LocalReady,
                        format!(
                            "local root `{}` exists",
                            entry
                                .local_root
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        ),
                    )
                } else {
                    (
                        ProvisionItemStatus::LocalMissing,
                        format!(
                            "local root `{}` does not exist",
                            entry
                                .local_root
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        ),
                    )
                };
                items.push(ProvisionPlanItem {
                    name,
                    tier: ProviderTier::Local,
                    status,
                    downloads: 0,
                    cache_dir: None,
                    detail,
                });
            }
            TomlEntryKind::PinnedArchive | TomlEntryKind::PinnedComponents => {
                let cache_dir = entry.cache_dir.as_ref().map(|p| p.display().to_string());
                if entry.cached {
                    items.push(ProvisionPlanItem {
                        name,
                        tier: ProviderTier::Pinned,
                        status: ProvisionItemStatus::Cached,
                        downloads: 0,
                        cache_dir,
                        detail: "already verified and unpacked in local toolchain cache".to_owned(),
                    });
                } else {
                    items.push(ProvisionPlanItem {
                    name,
                    tier: ProviderTier::Pinned,
                    status: ProvisionItemStatus::NeedsDownload,
                    downloads: entry.download_count,
                    cache_dir,
                    detail: format!(
                        "would download, SHA-256-verify, and unpack {} archive(s) via trusted resolver",
                        entry.download_count
                    ),
                });
                }
            }
            TomlEntryKind::Invalid => {
                items.push(ProvisionPlanItem {
                    name,
                    tier: ProviderTier::Invalid,
                    status: ProvisionItemStatus::Invalid,
                    downloads: 0,
                    cache_dir: None,
                    detail: "invalid anneal.toml entry".to_owned(),
                });
            }
        }
    }

    Ok(ProvisionReport {
        version: 1,
        ok: true,
        command: "toolchain provision",
        mode: "plan",
        applied: false,
        host_platform: env.host_platform.clone(),
        toolchain_cache_dir: env.toolchain_cache_dir.display().to_string(),
        items,
        provisioned: Vec::new(),
        notes,
    })
}

pub fn format_provision_human(report: &ProvisionReport) -> String {
    let mut out = String::new();
    let header = if report.applied {
        "toolchain provision (applied)"
    } else {
        "toolchain provision (dry-run plan; no downloads or writes)"
    };
    let _ = writeln!(out, "{header}");
    let _ = writeln!(out, "host platform   {}", report.host_platform);
    let _ = writeln!(out, "toolchain cache {}", report.toolchain_cache_dir);

    if report.applied && !report.provisioned.is_empty() {
        let _ = writeln!(out, "\nVerified toolchains:");
        for p in &report.provisioned {
            let state = if p.already_cached {
                "cached"
            } else {
                "provisioned"
            };
            let _ = writeln!(
                out,
                "  * {:<12} ({state})  [{}]",
                p.name,
                tier_label(p.tier)
            );
            let _ = writeln!(out, "    identity: {}", p.identity);
        }
    } else if !report.items.is_empty() {
        let _ = writeln!(out, "\nPlan:");
        for item in &report.items {
            let _ = writeln!(
                out,
                "  {:<12} {:<20} {}",
                item.name,
                provision_status_label(item.status),
                item.detail
            );
        }
    }

    for note in &report.notes {
        let _ = writeln!(out, "note: {note}");
    }

    if !report.applied
        && report
            .items
            .iter()
            .any(|i| i.status == ProvisionItemStatus::NeedsDownload)
    {
        let _ = writeln!(
        out,
        "\nRun `anneal toolchain provision --apply` to download, SHA-256-verify, and unpack pinned toolchains."
    );
    }
    out
}

fn unique_exact_version(tc: &DiscoveredToolchain) -> Option<String> {
    let versions: BTreeSet<&str> = tc
        .version_hints
        .iter()
        .filter_map(|h| h.exact_version.as_deref())
        .collect();
    if versions.len() == 1 {
        versions.into_iter().next().map(str::to_owned)
    } else {
        None
    }
}

fn collect_sources(tc: &DiscoveredToolchain) -> Vec<String> {
    let set: BTreeSet<String> = tc
        .evidence
        .iter()
        .map(|e| e.origin.clone())
        .chain(tc.version_hints.iter().map(|h| h.source.clone()))
        .collect();
    set.into_iter().collect()
}

fn normalize_toolchain_filter(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "nodejs" => "node".to_owned(),
        "golang" => "go".to_owned(),
        other => other.to_owned(),
    }
}

fn tier_label(tier: ProviderTier) -> &'static str {
    match tier {
        ProviderTier::Nix => "nix",
        ProviderTier::Pinned => "pinned",
        ProviderTier::Local => "local",
        ProviderTier::Host => "host",
        ProviderTier::Invalid => "invalid",
        ProviderTier::Missing => "missing",
    }
}

fn provision_status_label(status: ProvisionItemStatus) -> &'static str {
    match status {
        ProvisionItemStatus::NixReady => "nix_ready",
        ProvisionItemStatus::LocalReady => "local_ready",
        ProvisionItemStatus::LocalMissing => "local_missing",
        ProvisionItemStatus::Cached => "cached",
        ProvisionItemStatus::NeedsDownload => "needs_download",
        ProvisionItemStatus::UnsupportedPlatform => "unsupported_platform",
        ProvisionItemStatus::Invalid => "invalid",
        ProvisionItemStatus::NotConfigured => "not_configured",
    }
}
