//! `anneal toolchain pin`: download a toolchain archive/binary, compute (or
//! verify) its SHA-256 digest, and write a pinned `[toolchains.<name>]` stanza
//! into workspace `anneal.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use anneal_core::{Digest, DigestHasher};

const MAX_TOOLCHAIN_BYTES: u64 = 4 * 1024 * 1024 * 1024;

pub struct PinOptions {
    pub name: String,
    pub url: String,
    pub sha256: Option<String>,
    pub platform: Option<String>,
    pub format: Option<String>,
    pub strip_prefix: Option<String>,
    pub tools: Vec<String>,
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
