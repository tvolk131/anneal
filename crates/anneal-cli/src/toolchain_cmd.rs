//! `anneal toolchain pin` / `anneal toolchain add`: pin SHA-256 verified
//! toolchains into workspace `anneal.toml`.
//!
//! - `pin`: downloads a single archive/binary URL, computes (or verifies) its
//!   SHA-256, and writes `[toolchains.<name>]`.
//! - `add`: resolves official upstream release checksum manifests (`rust`,
//!   `node`, `pnpm`, `go`, `uv`, `nickel`) across target platforms and writes
//!   complete per-platform SHA-256 pins into `anneal.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anneal_core::{Digest, DigestHasher};

const MAX_TOOLCHAIN_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 32 * 1024 * 1024;

pub const DEFAULT_PLATFORMS: &[&str] = &[
    "macos-aarch64",
    "macos-x86_64",
    "linux-x86_64",
    "linux-aarch64",
];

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

pub fn add(root: &Path, opts: AddOptions) -> Result<i32, String> {
    let platforms: Vec<String> = if opts.platforms.is_empty() {
        DEFAULT_PLATFORMS.iter().map(|s| (*s).to_owned()).collect()
    } else {
        opts.platforms.clone()
    };
    let version = opts.version.trim();
    if version.is_empty() {
        return Err("toolchain version must not be empty".to_owned());
    }

    let resolved = match opts.preset.to_ascii_lowercase().as_str() {
        "rust" => resolve_rust_preset(version, &platforms)?,
        "node" | "nodejs" => resolve_node_preset(version, &platforms)?,
        "pnpm" => resolve_pnpm_preset(version, &platforms)?,
        "go" | "golang" => resolve_go_preset(version, &platforms)?,
        "uv" => resolve_uv_preset(version, &platforms)?,
        "nickel" => resolve_nickel_preset(version, &platforms)?,
        other => {
            return Err(format!(
                "unknown toolchain preset {other:?}; supported presets: rust, node, pnpm, go, uv, nickel"
            ));
        }
    };

    if resolved.platforms.is_empty() {
        return Err(format!(
            "preset `{}` version `{version}` matched none of the requested platforms ({})",
            resolved.name,
            platforms.join(", ")
        ));
    }

    write_preset_to_anneal_toml(root, &resolved)?;

    let plat_list: Vec<&str> = resolved.platforms.keys().map(String::as_str).collect();
    println!(
        "pinned toolchain `{}` ({version}) for [{}] in {}",
        resolved.name,
        plat_list.join(", "),
        root.join("anneal.toml").display()
    );
    Ok(0)
}

fn write_preset_to_anneal_toml(root: &Path, preset: &ResolvedPreset) -> Result<(), String> {
    let config_path = root.join("anneal.toml");
    let mut doc = load_or_init_toml(&config_path)?;

    let toolchains_tbl = doc
        .entry("toolchains".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "anneal.toml `[toolchains]` must be a TOML table".to_owned())?;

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

    let rendered = toml::to_string_pretty(&toml::Value::Table(doc))
        .map_err(|e| format!("serializing anneal.toml: {e}"))?;
    fs::write(&config_path, &rendered)
        .map_err(|e| format!("writing `{}`: {e}", config_path.display()))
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
            Digest::from_hex(&sha256).map_err(|e| {
                format!("invalid sha256 in Rust manifest for {pkg_name}/{triple}: {e}")
            })?;
            components.push(ResolvedComponent {
                url,
                sha256,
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
        out_plats.insert(
            plat.clone(),
            ResolvedPlatform {
                url: Some(format!("{base_url}/v{ver}/{chosen_file}")),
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
            Digest::from_hex(sha)
                .map_err(|e| format!("invalid sha256 in Go manifest for {filename}: {e}"))?;
            out_plats.insert(
                plat.clone(),
                ResolvedPlatform {
                    url: Some(format!("https://go.dev/dl/{filename}")),
                    sha256: Some(sha.to_owned()),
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
    let sums = fetch_text(&format!("{base_trimmed}/SHASUMS256.txt"))
        .ok()
        .map(|t| parse_shasums_text(&t))
        .unwrap_or_default();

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
        let url = format!("{base_trimmed}/{asset}");
        let sha256 = if let Some(h) = sums.get(asset) {
            h.clone()
        } else {
            fetch_and_hash(&url)?.0.to_hex()
        };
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
        let sha256 = if let Ok(text) = fetch_text(&sha_url) {
            first_hex_token(&text)
                .ok_or_else(|| format!("could not parse sha256 from {sha_url}"))?
        } else {
            fetch_and_hash(&url)?.0.to_hex()
        };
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
        let sha256 = if let Ok(text) = fetch_text(&sha_url) {
            first_hex_token(&text)
                .ok_or_else(|| format!("could not parse sha256 from {sha_url}"))?
        } else {
            fetch_and_hash(&url)?.0.to_hex()
        };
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

pub fn pin(root: &Path, opts: PinOptions) -> Result<i32, String> {
    if opts.name.trim().is_empty() {
        return Err("toolchain name must not be empty".to_owned());
    }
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

    // Load or initialize `<root>/anneal.toml`.
    let config_path = root.join("anneal.toml");
    let mut doc = if config_path.is_file() {
        let text = fs::read_to_string(&config_path)
            .map_err(|e| format!("reading `{}`: {e}", config_path.display()))?;
        match text.parse::<toml::Value>() {
            Ok(toml::Value::Table(t)) => t,
            Ok(_) => return Err("anneal.toml root must be a TOML table".to_owned()),
            Err(e) => return Err(format!("parsing `{}`: {e}", config_path.display())),
        }
    } else {
        toml::map::Map::new()
    };

    let toolchains_tbl = doc
        .entry("toolchains".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| "anneal.toml `[toolchains]` must be a TOML table".to_owned())?;

    let entry_tbl = toolchains_tbl
        .entry(opts.name.clone())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .ok_or_else(|| {
            format!(
                "anneal.toml `[toolchains.{}]` must be a TOML table",
                opts.name
            )
        })?;

    let target_tbl = if let Some(plat) = &opts.platform {
        let plats = entry_tbl
            .entry("platforms".to_owned())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| {
                format!(
                    "anneal.toml `[toolchains.{}.platforms]` must be a TOML table",
                    opts.name
                )
            })?;
        plats
            .entry(plat.clone())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .ok_or_else(|| {
                format!(
                    "anneal.toml `[toolchains.{}.platforms.{plat}]` must be a TOML table",
                    opts.name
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

    let rendered = toml::to_string_pretty(&toml::Value::Table(doc))
        .map_err(|e| format!("serializing anneal.toml: {e}"))?;
    fs::write(&config_path, &rendered)
        .map_err(|e| format!("writing `{}`: {e}", config_path.display()))?;

    println!(
        "pinned toolchain `{}`{} ({} bytes, sha256 = {}) in {}",
        opts.name,
        opts.platform
            .as_deref()
            .map(|p| format!(" [{p}]"))
            .unwrap_or_default(),
        bytes_read,
        hex,
        config_path.display()
    );
    Ok(0)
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
