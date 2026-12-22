//! `anneal toolchain`: discover, plan, pin, and provision SHA-256 verified
//! toolchains in workspace `anneal.toml`.
//!
//! Subcommands:
//! - `status`: read-only discovery of required toolchains, repository version
//!   hints, and active provider coverage across Nix (`ANNEAL_TOOLCHAIN_MANIFEST`),
//!   `anneal.toml`, and explicit host opt-in.
//! - `sync`: planning default (`--dry-run`) that produces a non-destructive
//!   pinning plan from exact repository version pins; pass `--apply` (and
//!   optionally `--provision`) to resolve official upstream checksum manifests
//!   and write `anneal.toml`.
//! - `provision`: planning default (`--dry-run`) that checks local toolchain
//!   cache readiness; pass `--apply` to download, SHA-256-verify, and unpack
//!   pinned toolchains via Anneal's existing trusted rule resolver.
//! - `add`: resolves official upstream release checksum manifests (`rust`,
//!   `node`, `pnpm`, `go`, `uv`, `nickel`) across target platforms and writes
//!   complete per-platform SHA-256 pins into `anneal.toml`.
//! - `doctor`: read-only first-use diagnostics with stable codes and ordered,
//!   effect-labelled next steps from a broken/missing provider to `anneal verify`.
//! - `pin`: downloads a single archive/binary URL, computes (or verifies) its
//!   SHA-256, and writes `[toolchains.<name>]`.

#[path = "toolchain_cmd/discover.rs"]
mod discover;

#[path = "toolchain_cmd/provider.rs"]
mod provider;

#[path = "toolchain_cmd/plan.rs"]
mod plan;

#[path = "toolchain_cmd/diagnose.rs"]
pub mod diagnose;

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anneal_core::{Digest, DigestHasher};
use serde::Serialize;

const MAX_TOOLCHAIN_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

static TMP_WRITE_NONCE: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_PLATFORMS: &[&str] = &[
    "macos-aarch64",
    "macos-x86_64",
    "linux-x86_64",
    "linux-aarch64",
];

/// CLI arguments for `anneal toolchain`.
#[derive(Clone, Debug, clap::Args)]
#[command(
    about = "Discover, plan, pin, and provision SHA-256 verified toolchains in `anneal.toml`.",
    after_help = "Workflow:\n  anneal toolchain doctor                 Diagnose first-use problems and print safe next steps\n  anneal toolchain status                 Inspect required toolchains and active providers\n  anneal toolchain sync                   Plan non-destructive SHA-256 pins (dry-run default)\n  anneal toolchain sync --apply           Resolve official checksum manifests into anneal.toml\n  anneal toolchain provision --apply      Pre-fetch and verify pinned toolchains into local cache\n\nSee `docs/toolchains.md` for provider tiers, supported presets, and safety rules."
)]
pub struct Args {
    #[command(subcommand)]
    pub command: ToolchainCommand,
}

#[derive(Clone, Debug, clap::Subcommand)]
pub enum ToolchainCommand {
    /// Diagnose missing, broken, or mismatched toolchains and print ordered safe next steps (read-only).
    #[command(
        after_help = "Read-only: no network, no file writes, no tool execution. Exits 1 while an error-level diagnostic would make `anneal verify` fail. JSON lists stable `code`s and steps tagged with their `effect` (read_only, nix_shell, writes_anneal_toml, downloads_verified, shell_env, manual_edit, verify, local_only_host_trust)."
    )]
    Doctor {
        /// Emit machine-readable version 1 JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Inspect discovered repository toolchain requirements, version hints, and active providers.
    Status {
        /// Emit machine-readable version 1 JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Plan (default) or apply non-destructive SHA-256 toolchain pins from discovered repo hints.
    #[command(
        after_help = "Default mode is read-only planning (zero network calls, zero file writes). Pass --apply to resolve official upstream checksum manifests and update anneal.toml without overwriting existing pins (use --update to refresh existing entries)."
    )]
    Sync {
        /// Resolve official checksum manifests and write SHA-256 pins into `anneal.toml`.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Plan changes without making network requests or writing `anneal.toml` (default).
        #[arg(long)]
        dry_run: bool,
        /// Also re-pin toolchains that already have an entry in `anneal.toml`.
        #[arg(long)]
        update: bool,
        /// Plan/pin into `anneal.toml` even for toolchains currently supplied by `ANNEAL_TOOLCHAIN_MANIFEST`.
        #[arg(long)]
        ignore_nix: bool,
        /// After pinning with `--apply`, also download and verify pinned toolchains into the local cache.
        #[arg(long, requires = "apply")]
        provision: bool,
        /// Comma-separated platforms to pin (default: `macos-aarch64,macos-x86_64,linux-x86_64,linux-aarch64`).
        #[arg(long, value_delimiter = ',', value_name = "OS-ARCH")]
        platforms: Vec<String>,
        /// Limit planning/syncing to specific toolchain names (comma-separated or repeatable).
        #[arg(long, value_delimiter = ',', value_name = "NAME")]
        only: Vec<String>,
        /// Emit machine-readable version 1 JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Inspect (default) or pre-fetch and SHA-256-verify pinned toolchains into the local cache.
    #[command(
        after_help = "Default mode inspects local cache readiness without network calls or writes. Pass --apply to download, verify, and unpack pinned toolchains using Anneal's trusted toolchain resolver."
    )]
    Provision {
        /// Optional toolchain names to provision (defaults to all entries configured in `anneal.toml`).
        #[arg(value_name = "NAME")]
        names: Vec<String>,
        /// Download, SHA-256-verify, and unpack pinned toolchains into the local toolchain cache.
        #[arg(long, conflicts_with = "dry_run")]
        apply: bool,
        /// Inspect cache readiness without downloading or unpacking (default).
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable version 1 JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Resolve an official upstream release manifest (`rust`, `node`, `pnpm`,
    /// `go`, `uv`, `nickel`) and write per-platform SHA-256 pins into `anneal.toml`.
    Add {
        /// Preset name: `rust`, `node`, `pnpm`, `go`, `uv`, or `nickel`.
        preset: String,
        /// Version string (e.g. `1.85.0`, `22.14.0`, `10.6.0`, `1.24.1`, `0.6.6`).
        version: String,
        /// Comma-separated platforms to pin (default: `macos-aarch64,macos-x86_64,linux-x86_64,linux-aarch64`).
        #[arg(long, value_delimiter = ',', value_name = "OS-ARCH")]
        platforms: Vec<String>,
        /// Resolve manifest and preview the pin without writing `anneal.toml`.
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable version 1 JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Download a toolchain archive/binary, compute its SHA-256, and pin it in `anneal.toml`.
    Pin {
        /// Logical toolchain name (e.g. `mytool`, `rust`, `node`, `nickel`).
        name: String,
        /// Download URL for the toolchain archive or binary.
        url: String,
        /// Optional expected SHA-256 hex digest to verify before writing.
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
        /// Optional platform key (e.g. `macos-aarch64`, `linux-x86_64`) to write under `platforms.<KEY>`.
        #[arg(long, value_name = "OS-ARCH")]
        platform: Option<String>,
        /// Archive format: `tar` (default) or `binary`.
        #[arg(long, value_name = "FMT")]
        format: Option<String>,
        /// Optional top-level directory prefix to strip when unpacking a tar archive.
        #[arg(long, value_name = "DIR")]
        strip_prefix: Option<String>,
        /// Logical tool mapping `NAME=RELATIVE_PATH` (repeatable, e.g. `--tool mytool=bin/mytool`).
        #[arg(long = "tool", value_name = "NAME=PATH")]
        tools: Vec<String>,
        /// Download and hash/verify the URL without writing `anneal.toml`.
        #[arg(long)]
        dry_run: bool,
        /// Emit machine-readable version 1 JSON output.
        #[arg(long)]
        json: bool,
    },
}

pub struct PinOptions {
    pub name: String,
    pub url: String,
    pub sha256: Option<String>,
    pub platform: Option<String>,
    pub format: Option<String>,
    pub strip_prefix: Option<String>,
    pub tools: Vec<String>,
}

pub struct AddOptions {
    pub preset: String,
    pub version: String,
    pub platforms: Vec<String>,
}

#[derive(Debug, Clone)]
struct ResolvedComponent {
    url: String,
    sha256: String,
    subdir: Option<String>,
}

#[derive(Debug, Clone)]
struct ResolvedPlatform {
    url: Option<String>,
    sha256: Option<String>,
    strip_prefix: Option<String>,
    components: Vec<ResolvedComponent>,
}

#[derive(Debug, Clone)]
struct ResolvedPreset {
    name: String,
    format: Option<String>,
    host_abi: Option<String>,
    tools: BTreeMap<String, String>,
    platforms: BTreeMap<String, ResolvedPlatform>,
}

#[derive(Debug, Serialize)]
struct AddReport {
    version: u32,
    ok: bool,
    command: &'static str,
    dry_run: bool,
    written: bool,
    name: String,
    preset: String,
    toolchain_version: String,
    platforms: Vec<String>,
    config_path: String,
}

#[derive(Debug, Serialize)]
struct PinReport {
    version: u32,
    ok: bool,
    command: &'static str,
    dry_run: bool,
    written: bool,
    name: String,
    url: String,
    sha256: String,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    platform: Option<String>,
    config_path: String,
}

/// Primary CLI entrypoint for `anneal toolchain ...`.
pub fn run(root: &Path, args: impl Borrow<Args>) -> Result<i32, String> {
    let (code, output) = render_run(root, args)?;
    print!("{output}");
    Ok(code)
}

/// Execute `anneal toolchain ...` and return `(exit_code, rendered_stdout)`.
pub fn render_run(root: &Path, args: impl Borrow<Args>) -> Result<(i32, String), String> {
    match &args.borrow().command {
        ToolchainCommand::Status { json } => run_status(root, *json),
        ToolchainCommand::Doctor { json } => run_doctor(root, *json),
        ToolchainCommand::Sync {
            apply,
            dry_run: _,
            update,
            ignore_nix,
            provision,
            platforms,
            only,
            json,
        } => run_sync(
            root,
            *apply,
            *update,
            *ignore_nix,
            *provision,
            platforms,
            only,
            *json,
        ),
        ToolchainCommand::Provision {
            names,
            apply,
            dry_run: _,
            json,
        } => run_provision(root, names, *apply, *json),
        ToolchainCommand::Add {
            preset,
            version,
            platforms,
            dry_run,
            json,
        } => run_add(
            root,
            AddOptions {
                preset: preset.clone(),
                version: version.clone(),
                platforms: platforms.clone(),
            },
            *dry_run,
            *json,
        ),
        ToolchainCommand::Pin {
            name,
            url,
            sha256,
            platform,
            format,
            strip_prefix,
            tools,
            dry_run,
            json,
        } => run_pin(
            root,
            PinOptions {
                name: name.clone(),
                url: url.clone(),
                sha256: sha256.clone(),
                platform: platform.clone(),
                format: format.clone(),
                strip_prefix: strip_prefix.clone(),
                tools: tools.clone(),
            },
            *dry_run,
            *json,
        ),
    }
}

fn run_status(root: &Path, json: bool) -> Result<(i32, String), String> {
    let discovery = discover::discover_repository(root)?;
    let env = provider::inspect_environment(root);
    let report = plan::build_status_report(&discovery, &env);
    let output = if json {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serializing toolchain status JSON: {e}"))?
        )
    } else {
        plan::format_status_human(&report)
    };
    Ok((0, output))
}

/// Read-only toolchain diagnostics for `anneal doctor` and `anneal toolchain doctor`.
pub fn doctor_report(root: &Path) -> Result<diagnose::DoctorReport, String> {
    let discovery = discover::discover_repository(root)?;
    let env = provider::inspect_environment(root);
    Ok(diagnose::diagnose(root, &discovery, &env))
}

fn run_doctor(root: &Path, json: bool) -> Result<(i32, String), String> {
    let report = doctor_report(root)?;
    let code = i32::from(!report.ready);
    let output = if json {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serializing toolchain doctor JSON: {e}"))?
        )
    } else {
        diagnose::format_doctor_human(&report)
    };
    Ok((code, output))
}

#[allow(clippy::too_many_arguments)]
fn run_sync(
    root: &Path,
    apply: bool,
    update: bool,
    ignore_nix: bool,
    provision: bool,
    platforms: &[String],
    only: &[String],
    json: bool,
) -> Result<(i32, String), String> {
    let platforms = normalize_platforms(platforms)?;
    let discovery = discover::discover_repository(root)?;
    let env = provider::inspect_environment(root);
    let mut report = plan::build_sync_plan(
        &discovery,
        &env,
        &plan::SyncPlanOptions {
            platforms: &platforms,
            only,
            update,
            ignore_nix,
        },
    )?;

    if apply {
        if let Some(err) = &env.anneal_toml_error {
            return Err(err.clone());
        }
        ensure_writable_anneal_toml(root)?;

        // Resolve all planned presets before writing anything so a network or
        // checksum error never leaves anneal.toml partially updated.
        let mut resolved_presets: Vec<(String, String, ResolvedPreset)> =
            Vec::with_capacity(report.plan.len());
        for item in &report.plan {
            let resolved = resolve_preset(&item.preset, &item.version, &item.platforms)?;
            if resolved.platforms.is_empty() {
                return Err(format!(
                    "preset `{}` version `{}` matched none of the requested platforms ({})",
                    resolved.name,
                    item.version,
                    item.platforms.join(", ")
                ));
            }
            resolved_presets.push((item.preset.clone(), item.version.clone(), resolved));
        }

        if !resolved_presets.is_empty() {
            let presets: Vec<&ResolvedPreset> =
                resolved_presets.iter().map(|(_, _, p)| p).collect();
            write_presets_to_anneal_toml(root, &presets)?;
            for (preset, version, resolved) in &resolved_presets {
                report.pinned.push(plan::AppliedPin {
                    name: resolved.name.clone(),
                    preset: preset.clone(),
                    version: version.clone(),
                    platforms: resolved.platforms.keys().cloned().collect(),
                });
            }
        }

        // Refresh provider environment after writing.
        let post_env = provider::inspect_environment(root);
        report.providers = plan::ProviderSummary::from_env(&post_env);

        if provision {
            // Provision every newly pinned toolchain whose platforms cover the host.
            let mut to_provision: BTreeSet<String> =
                report.pinned.iter().map(|p| p.name.clone()).collect();
            // Also provision any skipped pinned toolchains explicitly requested via --only.
            for name in only {
                let norm = match name.trim().to_ascii_lowercase().as_str() {
                    "nodejs" => "node".to_owned(),
                    "golang" => "go".to_owned(),
                    other => other.to_owned(),
                };
                if post_env.toml_entries.contains_key(&norm) {
                    to_provision.insert(norm);
                }
            }
            for name in to_provision {
                let Some(entry) = post_env.toml_entries.get(&name) else {
                    continue;
                };
                if !entry.current_platform_covered {
                    report.notes.push(format!(
                        "skipped provisioning `{name}` because requested platforms do not cover host platform `{}`",
                        post_env.host_platform
                    ));
                    continue;
                }
                let provisioned = provider::provision_via_trusted_resolver(root, &post_env, &name)?;
                report.provisioned.push(provisioned);
            }
        }

        report.mode = "apply";
        report.applied = true;
    }

    let output = if json {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serializing toolchain sync JSON: {e}"))?
        )
    } else {
        plan::format_sync_human(&report)
    };
    Ok((0, output))
}

fn run_provision(
    root: &Path,
    names: &[String],
    apply: bool,
    json: bool,
) -> Result<(i32, String), String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let env = provider::inspect_environment(root);
    let mut report = plan::build_provision_plan(&env, names)?;

    if apply {
        for item in &report.items {
            match item.status {
                plan::ProvisionItemStatus::NotConfigured
                | plan::ProvisionItemStatus::Invalid
                | plan::ProvisionItemStatus::UnsupportedPlatform
                | plan::ProvisionItemStatus::LocalMissing => {
                    return Err(format!("cannot provision `{}`: {}", item.name, item.detail));
                }
                plan::ProvisionItemStatus::NixReady
                | plan::ProvisionItemStatus::LocalReady
                | plan::ProvisionItemStatus::Cached
                | plan::ProvisionItemStatus::NeedsDownload => {}
            }
        }

        for item in &report.items {
            let provisioned = provider::provision_via_trusted_resolver(root, &env, &item.name)?;
            report.provisioned.push(provisioned);
        }
        report.mode = "apply";
        report.applied = true;
    }

    let output = if json {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serializing toolchain provision JSON: {e}"))?
        )
    } else {
        plan::format_provision_human(&report)
    };
    Ok((0, output))
}

pub fn add(root: &Path, opts: AddOptions) -> Result<i32, String> {
    let (code, output) = run_add(root, opts, false, false)?;
    print!("{output}");
    Ok(code)
}

fn run_add(
    root: &Path,
    opts: AddOptions,
    dry_run: bool,
    json: bool,
) -> Result<(i32, String), String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let platforms = normalize_platforms(&opts.platforms)?;
    let version = validate_preset_version(&opts.version)?;
    if !dry_run {
        ensure_writable_anneal_toml(root)?;
    }

    let resolved = resolve_preset(&opts.preset, version, &platforms)?;
    if resolved.platforms.is_empty() {
        return Err(format!(
            "preset `{}` version `{version}` matched none of the requested platforms ({})",
            resolved.name,
            platforms.join(", ")
        ));
    }

    if !dry_run {
        write_presets_to_anneal_toml(root, &[&resolved])?;
    }

    let plat_list: Vec<String> = resolved.platforms.keys().cloned().collect();
    let config_path = root.join("anneal.toml");
    let output = if json {
        let report = AddReport {
            version: 1,
            ok: true,
            command: "toolchain add",
            dry_run,
            written: !dry_run,
            name: resolved.name,
            preset: opts.preset.to_ascii_lowercase(),
            toolchain_version: version.to_owned(),
            platforms: plat_list,
            config_path: config_path.display().to_string(),
        };
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serializing toolchain add JSON: {e}"))?
        )
    } else if dry_run {
        format!(
            "would pin toolchain `{}` ({version}) for [{}] in {} (dry-run)\n",
            resolved.name,
            plat_list.join(", "),
            config_path.display()
        )
    } else {
        format!(
            "pinned toolchain `{}` ({version}) for [{}] in {}\n",
            resolved.name,
            plat_list.join(", "),
            config_path.display()
        )
    };
    Ok((0, output))
}

fn resolve_preset(
    preset: &str,
    version: &str,
    platforms: &[String],
) -> Result<ResolvedPreset, String> {
    match preset.to_ascii_lowercase().as_str() {
        "rust" => resolve_rust_preset(version, platforms),
        "node" | "nodejs" => resolve_node_preset(version, platforms),
        "pnpm" => resolve_pnpm_preset(version, platforms),
        "go" | "golang" => resolve_go_preset(version, platforms),
        "uv" => resolve_uv_preset(version, platforms),
        "nickel" => resolve_nickel_preset(version, platforms),
        other => Err(format!(
            "unknown toolchain preset {other:?}; supported presets: rust, node, pnpm, go, uv, nickel"
        )),
    }
}

fn normalize_platforms(platforms: &[String]) -> Result<Vec<String>, String> {
    if platforms.is_empty() {
        return Ok(DEFAULT_PLATFORMS.iter().map(|s| (*s).to_owned()).collect());
    }
    let mut out = Vec::with_capacity(platforms.len());
    for raw in platforms {
        let p = raw.trim();
        if !DEFAULT_PLATFORMS.contains(&p) {
            return Err(format!(
                "unsupported platform {p:?}; supported platforms: {}",
                DEFAULT_PLATFORMS.join(", ")
            ));
        }
        if !out.iter().any(|existing| existing == p) {
            out.push(p.to_owned());
        }
    }
    Ok(out)
}

fn validate_preset_version(raw: &str) -> Result<&str, String> {
    let version = raw.trim();
    if version.is_empty() {
        return Err("toolchain version must not be empty".to_owned());
    }
    if version.contains("..")
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        return Err(format!(
            "invalid toolchain version {version:?}; expected characters from [A-Za-z0-9._+-] without `..`"
        ));
    }
    Ok(version)
}

fn validate_toolchain_name(raw: &str) -> Result<&str, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("toolchain name must not be empty".to_owned());
    }
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !first_ok || !rest_ok {
        return Err(format!(
            "invalid toolchain name {name:?}; must start with an ASCII alphanumeric character and contain only [A-Za-z0-9._-]"
        ));
    }
    Ok(name)
}

fn validate_http_url(url: &str, context: &str) -> Result<(), String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(format!("refusing non-HTTP(S) URL {url:?} for {context}"));
    }
    Ok(())
}

fn ensure_writable_anneal_toml(root: &Path) -> Result<(), String> {
    let config_path = root.join("anneal.toml");
    match fs::symlink_metadata(&config_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(format!(
            "cannot write toolchains through a symlink or non-file `{}`",
            config_path.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("checking `{}`: {e}", config_path.display())),
    }
}

fn atomic_write_anneal_toml(
    root: &Path,
    doc: &toml::map::Map<String, toml::Value>,
) -> Result<(), String> {
    ensure_writable_anneal_toml(root)?;
    let config_path = root.join("anneal.toml");
    let rendered = toml::to_string_pretty(&toml::Value::Table(doc.clone()))
        .map_err(|e| format!("serializing anneal.toml: {e}"))?;
    let nonce = TMP_WRITE_NONCE.fetch_add(1, Ordering::Relaxed);
    let tmp_path = root.join(format!(".anneal.toml.tmp.{}.{nonce}", std::process::id()));
    fs::write(&tmp_path, &rendered)
        .map_err(|e| format!("writing temporary `{}`: {e}", tmp_path.display()))?;
    if let Err(e) = fs::rename(&tmp_path, &config_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("updating `{}`: {e}", config_path.display()));
    }
    Ok(())
}

#[cfg(test)]
fn write_preset_to_anneal_toml(root: &Path, preset: &ResolvedPreset) -> Result<(), String> {
    write_presets_to_anneal_toml(root, &[preset])
}

fn write_presets_to_anneal_toml(root: &Path, presets: &[&ResolvedPreset]) -> Result<(), String> {
    ensure_writable_anneal_toml(root)?;
    let config_path = root.join("anneal.toml");
    let mut doc = load_or_init_toml(&config_path)?;

    let toolchains_tbl = doc
        .entry("toolchains".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "anneal.toml `[toolchains]` must be a TOML table".to_owned())?;

    for preset in presets {
        let mut entry_tbl = toml::map::Map::new();
        if let Some(fmt) = &preset.format {
            entry_tbl.insert("format".to_owned(), toml::Value::String(fmt.clone()));
        }
        if let Some(abi) = &preset.host_abi {
            entry_tbl.insert("host_abi".to_owned(), toml::Value::String(abi.clone()));
        }
        if !preset.tools.is_empty() {
            let mut tools_tbl = toml::map::Map::new();
            for (k, v) in &preset.tools {
                tools_tbl.insert(k.clone(), toml::Value::String(v.clone()));
            }
            entry_tbl.insert("tools".to_owned(), toml::Value::Table(tools_tbl));
        }

        let mut plats_tbl = toml::map::Map::new();
        for (plat, spec) in &preset.platforms {
            let mut p = toml::map::Map::new();
            if let Some(url) = &spec.url {
                p.insert("url".to_owned(), toml::Value::String(url.clone()));
            }
            if let Some(sha256) = &spec.sha256 {
                p.insert("sha256".to_owned(), toml::Value::String(sha256.clone()));
            }
            if let Some(prefix) = &spec.strip_prefix {
                p.insert(
                    "strip_prefix".to_owned(),
                    toml::Value::String(prefix.clone()),
                );
            }
            if !spec.components.is_empty() {
                let mut arr = Vec::with_capacity(spec.components.len());
                for comp in &spec.components {
                    let mut c = toml::map::Map::new();
                    c.insert("url".to_owned(), toml::Value::String(comp.url.clone()));
                    c.insert(
                        "sha256".to_owned(),
                        toml::Value::String(comp.sha256.clone()),
                    );
                    if let Some(sub) = &comp.subdir {
                        c.insert("subdir".to_owned(), toml::Value::String(sub.clone()));
                    }
                    arr.push(toml::Value::Table(c));
                }
                p.insert("components".to_owned(), toml::Value::Array(arr));
            }
            plats_tbl.insert(plat.clone(), toml::Value::Table(p));
        }
        entry_tbl.insert("platforms".to_owned(), toml::Value::Table(plats_tbl));

        toolchains_tbl.insert(preset.name.clone(), toml::Value::Table(entry_tbl));
    }

    atomic_write_anneal_toml(root, &doc)
}

fn load_or_init_toml(config_path: &Path) -> Result<toml::map::Map<String, toml::Value>, String> {
    if config_path.is_file() {
        let text = fs::read_to_string(config_path)
            .map_err(|e| format!("reading `{}`: {e}", config_path.display()))?;
        match text.parse::<toml::Value>() {
            Ok(toml::Value::Table(t)) => Ok(t),
            Ok(_) => Err("anneal.toml root must be a TOML table".to_owned()),
            Err(e) => Err(format!("parsing `{}`: {e}", config_path.display())),
        }
    } else {
        Ok(toml::map::Map::new())
    }
}

fn rust_target_triple(platform: &str) -> Option<&'static str> {
    match platform {
        "macos-aarch64" => Some("aarch64-apple-darwin"),
        "macos-x86_64" => Some("x86_64-apple-darwin"),
        "linux-x86_64" => Some("x86_64-unknown-linux-gnu"),
        "linux-aarch64" => Some("aarch64-unknown-linux-gnu"),
        _ => None,
    }
}

fn resolve_rust_preset(version: &str, platforms: &[String]) -> Result<ResolvedPreset, String> {
    let base = std::env::var("ANNEAL_RUST_DIST_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://static.rust-lang.org/dist".to_owned());
    let manifest_url = format!("{}/channel-rust-{version}.toml", base.trim_end_matches('/'));
    validate_http_url(&manifest_url, "rust channel manifest")?;
    let text = fetch_text(&manifest_url)?;
    parse_rust_channel_manifest(&text, platforms)
}

fn parse_rust_channel_manifest(
    manifest_toml: &str,
    platforms: &[String],
) -> Result<ResolvedPreset, String> {
    let doc: toml::Value = manifest_toml
        .parse()
        .map_err(|e| format!("parsing Rust channel manifest: {e}"))?;
    let pkg = doc
        .get("pkg")
        .and_then(|v| v.as_table())
        .ok_or_else(|| "Rust channel manifest missing `[pkg]` table".to_owned())?;

    let mut out_plats = BTreeMap::new();
    for plat in platforms {
        let Some(triple) = rust_target_triple(plat) else {
            continue;
        };
        let mut components = Vec::new();
        let mut complete = true;
        for (pkg_name, subdir) in [
            ("rustc", "rustc".to_owned()),
            ("cargo", "cargo".to_owned()),
            ("rust-std", format!("rust-std-{triple}")),
        ] {
            let Some(target_tbl) = pkg
                .get(pkg_name)
                .and_then(|p| p.get("target"))
                .and_then(|t| t.get(triple))
                .and_then(|t| t.as_table())
            else {
                complete = false;
                break;
            };
            let available = target_tbl
                .get("available")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !available {
                complete = false;
                break;
            }
            let (url, sha256) = match (
                target_tbl.get("xz_url").and_then(|v| v.as_str()),
                target_tbl.get("xz_hash").and_then(|v| v.as_str()),
            ) {
                (Some(u), Some(h)) => (u.to_owned(), h.to_owned()),
                _ => match (
                    target_tbl.get("url").and_then(|v| v.as_str()),
                    target_tbl.get("hash").and_then(|v| v.as_str()),
                ) {
                    (Some(u), Some(h)) => (u.to_owned(), h.to_owned()),
                    _ => {
                        complete = false;
                        break;
                    }
                },
            };
            validate_http_url(&url, &format!("rust component {pkg_name}/{triple}"))?;
            let normalized_sha = Digest::from_hex(&sha256)
                .map_err(|e| {
                    format!("invalid sha256 in Rust manifest for {pkg_name}/{triple}: {e}")
                })?
                .to_hex();
            components.push(ResolvedComponent {
                url,
                sha256: normalized_sha,
                subdir: Some(subdir),
            });
        }
        if complete && components.len() == 3 {
            out_plats.insert(
                plat.clone(),
                ResolvedPlatform {
                    url: None,
                    sha256: None,
                    strip_prefix: None,
                    components,
                },
            );
        }
    }

    Ok(ResolvedPreset {
        name: "rust".to_owned(),
        format: None,
        host_abi: Some("rust-linker".to_owned()),
        tools: BTreeMap::from([
            ("cargo".to_owned(), "bin/cargo".to_owned()),
            ("rustc".to_owned(), "bin/rustc".to_owned()),
        ]),
        platforms: out_plats,
    })
}

fn resolve_node_preset(version: &str, platforms: &[String]) -> Result<ResolvedPreset, String> {
    let ver = version.strip_prefix('v').unwrap_or(version);
    let base = std::env::var("ANNEAL_NODE_DIST_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://nodejs.org/dist".to_owned());
    let base_trimmed = base.trim_end_matches('/');
    let sums_url = format!("{base_trimmed}/v{ver}/SHASUMS256.txt");
    validate_http_url(&sums_url, "node SHASUMS256.txt")?;
    let text = fetch_text(&sums_url)?;
    parse_node_shasums(base_trimmed, ver, &text, platforms)
}

fn parse_node_shasums(
    base_url: &str,
    ver: &str,
    shasums: &str,
    platforms: &[String],
) -> Result<ResolvedPreset, String> {
    let sums = parse_shasums_text(shasums);
    let mut out_plats = BTreeMap::new();
    for plat in platforms {
        let Some((suffix, ext)) = (match plat.as_str() {
            "macos-aarch64" => Some(("darwin-arm64", "tar.gz")),
            "macos-x86_64" => Some(("darwin-x64", "tar.gz")),
            "linux-x86_64" => Some(("linux-x64", "tar.xz")),
            "linux-aarch64" => Some(("linux-arm64", "tar.xz")),
            _ => None,
        }) else {
            continue;
        };
        let prefix = format!("node-v{ver}-{suffix}");
        let filename = format!("{prefix}.{ext}");
        let fallback_filename = format!("{prefix}.tar.gz");
        let (chosen_file, sha) = if let Some(h) = sums.get(&filename) {
            (filename, h.clone())
        } else if let Some(h) = sums.get(&fallback_filename) {
            (fallback_filename, h.clone())
        } else {
            continue;
        };
        let url = format!("{base_url}/v{ver}/{chosen_file}");
        validate_http_url(&url, "node archive")?;
        out_plats.insert(
            plat.clone(),
            ResolvedPlatform {
                url: Some(url),
                sha256: Some(sha),
                strip_prefix: Some(prefix),
                components: Vec::new(),
            },
        );
    }

    Ok(ResolvedPreset {
        name: "node".to_owned(),
        format: Some("tar".to_owned()),
        host_abi: None,
        tools: BTreeMap::from([
            ("node".to_owned(), "bin/node".to_owned()),
            ("npm".to_owned(), "bin/npm".to_owned()),
            ("npx".to_owned(), "bin/npx".to_owned()),
        ]),
        platforms: out_plats,
    })
}

fn resolve_go_preset(version: &str, platforms: &[String]) -> Result<ResolvedPreset, String> {
    let ver = version.strip_prefix("go").unwrap_or(version);
    let url = std::env::var("ANNEAL_GO_DIST_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://go.dev/dl/?mode=json&include=all".to_owned());
    validate_http_url(&url, "go releases manifest")?;
    let text = fetch_text(&url)?;
    parse_go_releases_json(ver, &text, platforms)
}

fn parse_go_releases_json(
    ver: &str,
    json_text: &str,
    platforms: &[String],
) -> Result<ResolvedPreset, String> {
    let releases: serde_json::Value =
        serde_json::from_str(json_text).map_err(|e| format!("parsing Go releases JSON: {e}"))?;
    let target_ver = format!("go{ver}");
    let release = releases
        .as_array()
        .and_then(|arr| {
            arr.iter()
                .find(|r| r.get("version").and_then(|v| v.as_str()) == Some(target_ver.as_str()))
        })
        .ok_or_else(|| format!("Go release `{target_ver}` not found in Go download manifest"))?;
    let files = release
        .get("files")
        .and_then(|f| f.as_array())
        .ok_or_else(|| format!("Go release `{target_ver}` missing `files` array"))?;

    let mut out_plats = BTreeMap::new();
    for plat in platforms {
        let Some((want_os, want_arch)) = (match plat.as_str() {
            "macos-aarch64" => Some(("darwin", "arm64")),
            "macos-x86_64" => Some(("darwin", "amd64")),
            "linux-x86_64" => Some(("linux", "amd64")),
            "linux-aarch64" => Some(("linux", "arm64")),
            _ => None,
        }) else {
            continue;
        };
        let found = files.iter().find(|f| {
            f.get("kind").and_then(|v| v.as_str()) == Some("archive")
                && f.get("os").and_then(|v| v.as_str()) == Some(want_os)
                && f.get("arch").and_then(|v| v.as_str()) == Some(want_arch)
                && f.get("filename")
                    .and_then(|v| v.as_str())
                    .is_some_and(|n| n.ends_with(".tar.gz"))
        });
        if let Some(f) = found {
            let filename = f["filename"].as_str().unwrap_or_default();
            let sha = f["sha256"].as_str().unwrap_or_default();
            let norm_sha = Digest::from_hex(sha)
                .map_err(|e| format!("invalid sha256 in Go manifest for {filename}: {e}"))?
                .to_hex();
            out_plats.insert(
                plat.clone(),
                ResolvedPlatform {
                    url: Some(format!("https://go.dev/dl/{filename}")),
                    sha256: Some(norm_sha),
                    strip_prefix: Some("go".to_owned()),
                    components: Vec::new(),
                },
            );
        }
    }

    Ok(ResolvedPreset {
        name: "go".to_owned(),
        format: Some("tar".to_owned()),
        host_abi: None,
        tools: BTreeMap::from([
            ("go".to_owned(), "bin/go".to_owned()),
            ("gofmt".to_owned(), "bin/gofmt".to_owned()),
        ]),
        platforms: out_plats,
    })
}

fn resolve_pnpm_preset(version: &str, platforms: &[String]) -> Result<ResolvedPreset, String> {
    let ver = version.strip_prefix('v').unwrap_or(version);
    let base = std::env::var("ANNEAL_PNPM_DIST_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("https://github.com/pnpm/pnpm/releases/download/v{ver}"));
    let base_trimmed = base.trim_end_matches('/');
    let sums_url = format!("{base_trimmed}/SHASUMS256.txt");
    validate_http_url(&sums_url, "pnpm SHASUMS256.txt")?;
    let sums_text = fetch_text(&sums_url).map_err(|e| {
        format!(
            "pnpm release v{ver} checksum manifest unavailable ({e}); refusing unverified binary download — verify SHA-256 out-of-band and use `anneal toolchain pin pnpm <url> --sha256 <HEX> --platform <OS-ARCH> --format binary --tool pnpm=bin/pnpm`"
        )
    })?;
    let sums = parse_shasums_text(&sums_text);

    let mut out_plats = BTreeMap::new();
    for plat in platforms {
        let Some(asset) = (match plat.as_str() {
            "macos-aarch64" => Some("pnpm-macos-arm64"),
            "macos-x86_64" => Some("pnpm-macos-x64"),
            "linux-x86_64" => Some("pnpm-linux-x64"),
            "linux-aarch64" => Some("pnpm-linux-arm64"),
            _ => None,
        }) else {
            continue;
        };
        let Some(sha256) = sums.get(asset).cloned() else {
            continue;
        };
        let url = format!("{base_trimmed}/{asset}");
        validate_http_url(&url, "pnpm binary")?;
        out_plats.insert(
            plat.clone(),
            ResolvedPlatform {
                url: Some(url),
                sha256: Some(sha256),
                strip_prefix: None,
                components: Vec::new(),
            },
        );
    }

    Ok(ResolvedPreset {
        name: "pnpm".to_owned(),
        format: Some("binary".to_owned()),
        host_abi: None,
        tools: BTreeMap::from([("pnpm".to_owned(), "bin/pnpm".to_owned())]),
        platforms: out_plats,
    })
}

fn resolve_uv_preset(version: &str, platforms: &[String]) -> Result<ResolvedPreset, String> {
    let ver = version.strip_prefix('v').unwrap_or(version);
    let base = std::env::var("ANNEAL_UV_DIST_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("https://github.com/astral-sh/uv/releases/download/{ver}"));
    let base_trimmed = base.trim_end_matches('/');

    let mut out_plats = BTreeMap::new();
    for plat in platforms {
        let Some(triple) = rust_target_triple(plat) else {
            continue;
        };
        let prefix = format!("uv-{triple}");
        let archive = format!("{prefix}.tar.gz");
        let url = format!("{base_trimmed}/{archive}");
        let sha_url = format!("{url}.sha256");
        validate_http_url(&sha_url, "uv checksum sidecar")?;
        let text = fetch_text(&sha_url).map_err(|e| {
            format!(
                "uv release {ver} checksum sidecar unavailable for `{plat}` ({e}); refusing unverified archive download — verify SHA-256 out-of-band and use `anneal toolchain pin uv <url> --sha256 <HEX> --platform {plat} --strip-prefix {prefix} --tool uv=uv`"
            )
        })?;
        let sha256 = first_hex_token(&text)
            .ok_or_else(|| format!("could not parse sha256 from {sha_url}"))?;
        out_plats.insert(
            plat.clone(),
            ResolvedPlatform {
                url: Some(url),
                sha256: Some(sha256),
                strip_prefix: Some(prefix),
                components: Vec::new(),
            },
        );
    }

    Ok(ResolvedPreset {
        name: "uv".to_owned(),
        format: Some("tar".to_owned()),
        host_abi: None,
        tools: BTreeMap::from([
            ("uv".to_owned(), "uv".to_owned()),
            ("uvx".to_owned(), "uvx".to_owned()),
        ]),
        platforms: out_plats,
    })
}

fn resolve_nickel_preset(version: &str, platforms: &[String]) -> Result<ResolvedPreset, String> {
    let ver = version.strip_prefix('v').unwrap_or(version);
    let base = std::env::var("ANNEAL_NICKEL_DIST_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("https://github.com/tweag/nickel/releases/download/{ver}"));
    let base_trimmed = base.trim_end_matches('/');

    let mut out_plats = BTreeMap::new();
    for plat in platforms {
        let Some(asset) = (match plat.as_str() {
            "macos-aarch64" => Some("nickel-arm64-macos"),
            "linux-x86_64" => Some("nickel-x86_64-linux"),
            "linux-aarch64" => Some("nickel-arm64-linux"),
            _ => None,
        }) else {
            continue;
        };
        let url = format!("{base_trimmed}/{asset}");
        let sha_url = format!("{url}.sha256");
        validate_http_url(&sha_url, "nickel checksum sidecar")?;
        let text = fetch_text(&sha_url).map_err(|e| {
            format!(
                "nickel release {ver} checksum sidecar unavailable for `{plat}` ({e}); refusing unverified binary download — verify SHA-256 out-of-band and use `anneal toolchain pin nickel <url> --sha256 <HEX> --platform {plat} --format binary --tool nickel=bin/nickel`"
            )
        })?;
        let sha256 = first_hex_token(&text)
            .ok_or_else(|| format!("could not parse sha256 from {sha_url}"))?;
        out_plats.insert(
            plat.clone(),
            ResolvedPlatform {
                url: Some(url),
                sha256: Some(sha256),
                strip_prefix: None,
                components: Vec::new(),
            },
        );
    }

    Ok(ResolvedPreset {
        name: "nickel".to_owned(),
        format: Some("binary".to_owned()),
        host_abi: None,
        tools: BTreeMap::from([("nickel".to_owned(), "bin/nickel".to_owned())]),
        platforms: out_plats,
    })
}

fn parse_shasums_text(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        if Digest::from_hex(hash).is_ok() {
            let clean = file.trim_start_matches('*').trim_start_matches("./");
            out.insert(clean.to_owned(), hash.to_ascii_lowercase());
        }
    }
    out
}

fn first_hex_token(text: &str) -> Option<String> {
    for tok in text.split_whitespace() {
        if Digest::from_hex(tok).is_ok() {
            return Some(tok.to_ascii_lowercase());
        }
    }
    None
}

fn fetch_text(url: &str) -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into();
    let mut resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("fetching {url}: {e}"))?;
    let bytes = resp
        .body_mut()
        .with_config()
        .limit(MAX_MANIFEST_BYTES)
        .read_to_vec()
        .map_err(|e| format!("reading {url}: {e}"))?;
    String::from_utf8(bytes).map_err(|e| format!("non-UTF-8 manifest from {url}: {e}"))
}

fn run_pin(
    root: &Path,
    opts: PinOptions,
    dry_run: bool,
    json: bool,
) -> Result<(i32, String), String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let name = validate_toolchain_name(&opts.name)?.to_owned();
    validate_http_url(&opts.url, &format!("toolchain `{name}`"))?;
    if let Some(fmt) = &opts.format {
        if fmt != "tar" && fmt != "binary" {
            return Err(format!(
                "invalid --format {fmt:?}; expected `tar` or `binary`"
            ));
        }
    }

    let mut parsed_tools: BTreeMap<String, String> = BTreeMap::new();
    for spec in &opts.tools {
        let Some((tool, rel_path)) = spec.split_once('=') else {
            return Err(format!(
                "invalid --tool {spec:?}; expected `NAME=RELATIVE_PATH` (e.g. `mytool=bin/mytool`)"
            ));
        };
        if tool.trim().is_empty() || rel_path.trim().is_empty() {
            return Err(format!("invalid --tool {spec:?}: empty name or path"));
        }
        parsed_tools.insert(tool.trim().to_owned(), rel_path.trim().to_owned());
    }

    if !dry_run {
        ensure_writable_anneal_toml(root)?;
    }

    // Stream-download the URL and compute its SHA-256 without buffering in RAM.
    let (digest, bytes_read) = fetch_and_hash(&opts.url)?;
    let hex = digest.to_hex();
    if let Some(expected_hex) = &opts.sha256 {
        let expected = Digest::from_hex(expected_hex)
            .map_err(|e| format!("invalid --sha256 {expected_hex:?}: {e}"))?;
        if digest != expected {
            return Err(format!(
                "SHA-256 mismatch for {}: expected {}, downloaded {}",
                opts.url,
                expected.to_hex(),
                hex
            ));
        }
    }

    let config_path = root.join("anneal.toml");
    if !dry_run {
        let mut doc = load_or_init_toml(&config_path)?;

        let toolchains_tbl = doc
            .entry("toolchains".to_owned())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| "anneal.toml `[toolchains]` must be a TOML table".to_owned())?;

        let entry_tbl = toolchains_tbl
            .entry(name.clone())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| format!("anneal.toml `[toolchains.{name}]` must be a TOML table"))?;

        let target_tbl = if let Some(plat) = &opts.platform {
            let plats = entry_tbl
                .entry("platforms".to_owned())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    format!("anneal.toml `[toolchains.{name}.platforms]` must be a TOML table")
                })?;
            plats
                .entry(plat.clone())
                .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
                .as_table_mut()
                .ok_or_else(|| {
                    format!(
                        "anneal.toml `[toolchains.{name}.platforms.{plat}]` must be a TOML table"
                    )
                })?
        } else {
            entry_tbl
        };

        target_tbl.insert("url".to_owned(), toml::Value::String(opts.url.clone()));
        target_tbl.insert("sha256".to_owned(), toml::Value::String(hex.clone()));
        if let Some(prefix) = &opts.strip_prefix {
            target_tbl.insert(
                "strip_prefix".to_owned(),
                toml::Value::String(prefix.clone()),
            );
        }
        if let Some(fmt) = &opts.format {
            target_tbl.insert("format".to_owned(), toml::Value::String(fmt.clone()));
        }
        if !parsed_tools.is_empty() {
            let mut tools_tbl = toml::map::Map::new();
            for (k, v) in parsed_tools {
                tools_tbl.insert(k, toml::Value::String(v));
            }
            target_tbl.insert("tools".to_owned(), toml::Value::Table(tools_tbl));
        }

        atomic_write_anneal_toml(root, &doc)?;
    }

    let output = if json {
        let report = PinReport {
            version: 1,
            ok: true,
            command: "toolchain pin",
            dry_run,
            written: !dry_run,
            name,
            url: opts.url,
            sha256: hex,
            bytes: bytes_read,
            platform: opts.platform,
            config_path: config_path.display().to_string(),
        };
        format!(
            "{}\n",
            serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serializing toolchain pin JSON: {e}"))?
        )
    } else if dry_run {
        format!(
            "would pin toolchain `{}`{} ({} bytes, sha256 = {}) in {} (dry-run)\n",
            name,
            opts.platform
                .as_deref()
                .map(|p| format!(" [{p}]"))
                .unwrap_or_default(),
            bytes_read,
            hex,
            config_path.display()
        )
    } else {
        format!(
            "pinned toolchain `{}`{} ({} bytes, sha256 = {}) in {}\n",
            name,
            opts.platform
                .as_deref()
                .map(|p| format!(" [{p}]"))
                .unwrap_or_default(),
            bytes_read,
            hex,
            config_path.display()
        )
    };
    Ok((0, output))
}

fn fetch_and_hash(url: &str) -> Result<(Digest, u64), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(300)))
        .build()
        .into();
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("downloading {url}: {e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut hasher = DigestHasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("reading response from {url}: {e}"))?;
        if n == 0 {
            break;
        }
        total = total.saturating_add(n as u64);
        if total > MAX_TOOLCHAIN_BYTES {
            return Err(format!(
                "download from {url} exceeded limit ({MAX_TOOLCHAIN_BYTES} bytes)"
            ));
        }
        hasher.update(&buf[..n]);
    }
    Ok((hasher.finalize(), total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rust_channel_manifest_and_writes_components_toml() {
        let h1 = Digest::of(b"rustc-mac").to_hex();
        let h2 = Digest::of(b"cargo-mac").to_hex();
        let h3 = Digest::of(b"std-mac").to_hex();
        let h4 = Digest::of(b"rustc-lin").to_hex();
        let h5 = Digest::of(b"cargo-lin").to_hex();
        let h6 = Digest::of(b"std-lin").to_hex();
        let manifest = format!(
            r#"
manifest-version = "2"
[pkg.rustc.target.aarch64-apple-darwin]
available = true
xz_url = "https://static.rust-lang.org/dist/rustc-1.85.0-aarch64-apple-darwin.tar.xz"
xz_hash = "{h1}"
[pkg.cargo.target.aarch64-apple-darwin]
available = true
xz_url = "https://static.rust-lang.org/dist/cargo-1.85.0-aarch64-apple-darwin.tar.xz"
xz_hash = "{h2}"
[pkg.rust-std.target.aarch64-apple-darwin]
available = true
xz_url = "https://static.rust-lang.org/dist/rust-std-1.85.0-aarch64-apple-darwin.tar.xz"
xz_hash = "{h3}"
[pkg.rustc.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/rustc-1.85.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "{h4}"
[pkg.cargo.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/cargo-1.85.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "{h5}"
[pkg.rust-std.target.x86_64-unknown-linux-gnu]
available = true
xz_url = "https://static.rust-lang.org/dist/rust-std-1.85.0-x86_64-unknown-linux-gnu.tar.xz"
xz_hash = "{h6}"
"#
        );
        let plats = vec!["macos-aarch64".to_owned(), "linux-x86_64".to_owned()];
        let preset = parse_rust_channel_manifest(&manifest, &plats).unwrap();
        assert_eq!(preset.name, "rust");
        assert_eq!(preset.host_abi.as_deref(), Some("rust-linker"));
        assert_eq!(preset.platforms.len(), 2);
        assert_eq!(preset.platforms["macos-aarch64"].components.len(), 3);
        assert_eq!(
            preset.platforms["macos-aarch64"].components[2]
                .subdir
                .as_deref(),
            Some("rust-std-aarch64-apple-darwin")
        );

        let dir = tempfile::tempdir().unwrap();
        write_preset_to_anneal_toml(dir.path(), &preset).unwrap();
        let written = fs::read_to_string(dir.path().join("anneal.toml")).unwrap();
        assert!(written.contains("[toolchains.rust]"));
        assert!(written.contains("host_abi = \"rust-linker\""));
        assert!(written.contains(&h1));
        assert!(written.contains(&h6));
    }

    #[test]
    fn parses_node_shasums_and_go_releases_json() {
        let h_mac = Digest::of(b"node-mac").to_hex();
        let h_lin = Digest::of(b"node-lin").to_hex();
        let shasums = format!(
            "{h_mac}  node-v22.14.0-darwin-arm64.tar.gz\n\
             {h_lin}  node-v22.14.0-linux-x64.tar.xz\n"
        );
        let node = parse_node_shasums(
            "https://nodejs.org/dist",
            "22.14.0",
            &shasums,
            &["macos-aarch64".to_owned(), "linux-x86_64".to_owned()],
        )
        .unwrap();
        assert_eq!(node.platforms.len(), 2);
        assert_eq!(
            node.platforms["macos-aarch64"].sha256.as_deref(),
            Some(h_mac.as_str())
        );
        assert_eq!(
            node.platforms["linux-x86_64"].strip_prefix.as_deref(),
            Some("node-v22.14.0-linux-x64")
        );

        let go_sha = Digest::of(b"go-tar").to_hex();
        let go_json = format!(
            r#"[{{"version":"go1.24.1","files":[
                {{"filename":"go1.24.1.darwin-arm64.tar.gz","os":"darwin","arch":"arm64","sha256":"{go_sha}","kind":"archive"}}
            ]}}]"#
        );
        let go = parse_go_releases_json("1.24.1", &go_json, &["macos-aarch64".to_owned()]).unwrap();
        assert_eq!(go.platforms.len(), 1);
        assert_eq!(
            go.platforms["macos-aarch64"].url.as_deref(),
            Some("https://go.dev/dl/go1.24.1.darwin-arm64.tar.gz")
        );
        assert_eq!(
            go.platforms["macos-aarch64"].strip_prefix.as_deref(),
            Some("go")
        );
    }
}
