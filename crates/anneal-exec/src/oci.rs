//! Daemonless, deterministic OCI Image Layout + Docker `manifest.json` packager.
//!
//! Runs purely in-process over declared CAS inputs (zero subprocesses, zero
//! Docker daemon, zero host filesystem reads, fixed epoch timestamps, fixed
//! gzip header metadata), producing byte-identical `.oci.tar` archives across
//! macOS and Linux.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

use anneal_action::{Action, ArtifactKind, InputSource, OciImageSpec};
use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_snapshot::tree::{decode_manifest, TreeEntryKind};
use flate2::{Compression, GzBuilder};
use serde_json::{json, Map, Value};

const OCI_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.image.config.v1+json";
const OCI_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const OCI_INDEX_MEDIA_TYPE: &str = "application/vnd.oci.image.index.v1+json";
const OCI_LAYER_GZIP_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const EPOCH_RFC3339: &str = "1970-01-01T00:00:00Z";

/// Build a deterministic OCI image tarball from `action`'s resolved CAS inputs
/// and admit the resulting tarball directly into `cas`.
pub(crate) fn build_oci_image(
    spec: &OciImageSpec,
    action: &Action,
    cas: &Cas,
) -> Result<Digest, String> {
    // 1. Optional base OCI image tarball: extract its blobs, layers, and config.
    let mut base_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut base_layers: Vec<Value> = Vec::new();
    let mut base_diff_ids: Vec<String> = Vec::new();
    let mut base_history: Vec<Value> = Vec::new();
    let mut base_config_obj: Map<String, Value> = Map::new();

    if let Some(base_name) = &spec.base_input {
        let base_input = action
            .inputs()
            .get(base_name)
            .ok_or_else(|| format!("oci_image: missing base input `{base_name}`"))?;
        let InputSource::Blob(base_digest) = base_input.source else {
            return Err(format!(
                "oci_image: base input `{base_name}` was not resolved to a CAS blob"
            ));
        };
        let base_bytes = cas
            .get(&base_digest)
            .map_err(|e| format!("reading base OCI tarball {base_digest}: {e}"))?
            .ok_or_else(|| format!("base OCI tarball blob {base_digest} missing from CAS"))?;
        load_base_oci_tar(
            &base_bytes,
            &mut base_blobs,
            &mut base_layers,
            &mut base_diff_ids,
            &mut base_history,
            &mut base_config_obj,
        )?;
    }

    // 2. Collect all layer entries from declared non-base inputs (sorted by path).
    #[derive(Clone)]
    enum LayerItem {
        File { bytes: Vec<u8>, mode: u32 },
        Symlink { target: String },
        Dir,
    }
    let mut layer_entries: BTreeMap<String, LayerItem> = BTreeMap::new();

    for (name, input) in action.inputs() {
        if spec.base_input.as_deref() == Some(name.as_str()) {
            continue;
        }
        let InputSource::Blob(digest) = input.source else {
            return Err(format!(
                "oci_image: input `{name}` was not resolved to a CAS blob"
            ));
        };
        let dest_root = normalize_tar_path(&input.path);
        match input.kind {
            ArtifactKind::File | ArtifactKind::Executable => {
                let bytes = cas
                    .get(&digest)
                    .map_err(|e| format!("reading CAS input `{name}` ({digest}): {e}"))?
                    .ok_or_else(|| format!("CAS blob {digest} missing for `{name}`"))?;
                let mode = if input.kind == ArtifactKind::Executable {
                    0o755
                } else {
                    0o644
                };
                layer_entries.insert(dest_root, LayerItem::File { bytes, mode });
            }
            ArtifactKind::Tree => {
                let manifest = decode_manifest(cas, &digest)
                    .map_err(|e| format!("decoding tree input `{name}` ({digest}): {e}"))?;
                layer_entries
                    .entry(dest_root.clone())
                    .or_insert(LayerItem::Dir);
                for entry in manifest {
                    let rel = normalize_tar_path(&entry.path);
                    let full = if rel.is_empty() {
                        dest_root.clone()
                    } else {
                        format!("{dest_root}/{rel}")
                    };
                    match entry.kind {
                        TreeEntryKind::File {
                            digest: fd,
                            executable,
                        } => {
                            let bytes = cas
                                .get(&fd)
                                .map_err(|e| format!("reading tree file `{full}` ({fd}): {e}"))?
                                .ok_or_else(|| {
                                    format!("tree file blob {fd} missing for `{full}`")
                                })?;
                            layer_entries.insert(
                                full,
                                LayerItem::File {
                                    bytes,
                                    mode: if executable { 0o755 } else { 0o644 },
                                },
                            );
                        }
                        TreeEntryKind::Symlink(target) => {
                            layer_entries.insert(full, LayerItem::Symlink { target });
                        }
                        TreeEntryKind::Dir => {
                            layer_entries.entry(full).or_insert(LayerItem::Dir);
                        }
                    }
                }
            }
        }
    }

    // Ensure every ancestor directory appears explicitly in sorted order.
    let mut dirs_needed: BTreeSet<String> = BTreeSet::new();
    for path in layer_entries.keys() {
        let mut cur = Path::new(path).parent();
        while let Some(p) = cur {
            let s = normalize_tar_path(p);
            if s.is_empty() {
                break;
            }
            dirs_needed.insert(s);
            cur = p.parent();
        }
    }
    for dir in dirs_needed {
        layer_entries.entry(dir).or_insert(LayerItem::Dir);
    }

    // 3. Assemble deterministic uncompressed layer tar + gzip blob (if non-empty).
    let mut all_blobs = base_blobs;
    let mut all_layers = base_layers;
    let mut all_diff_ids = base_diff_ids;
    let mut all_history = base_history;

    if !layer_entries.is_empty() {
        let mut layer_tar = TarWriter::new();
        for (path, item) in &layer_entries {
            match item {
                LayerItem::Dir => layer_tar.append_dir(path, 0o755)?,
                LayerItem::File { bytes, mode } => layer_tar.append_file(path, bytes, *mode)?,
                LayerItem::Symlink { target } => layer_tar.append_symlink(path, target)?,
            }
        }
        let uncompressed = layer_tar.finish();
        let diff_id = format!("sha256:{}", Digest::of(&uncompressed).to_hex());

        let mut gz = GzBuilder::new()
            .mtime(0)
            .operating_system(3) // Unix
            .write(Vec::new(), Compression::default());
        gz.write_all(&uncompressed)
            .map_err(|e| format!("gzip-compressing OCI layer: {e}"))?;
        let compressed = gz
            .finish()
            .map_err(|e| format!("finalizing OCI layer gzip stream: {e}"))?;
        let layer_hex = Digest::of(&compressed).to_hex();
        let layer_len = compressed.len() as u64;

        all_blobs.insert(layer_hex.clone(), compressed);
        all_diff_ids.push(diff_id);
        all_layers.push(json!({
            "mediaType": OCI_LAYER_GZIP_MEDIA_TYPE,
            "digest": format!("sha256:{layer_hex}"),
            "size": layer_len,
        }));
        all_history.push(json!({
            "created": EPOCH_RFC3339,
            "created_by": "anneal oci_image",
        }));
    }

    // 4. Build merged OCI image config JSON.
    let mut cfg = base_config_obj;
    if !spec.entrypoint.is_empty() {
        cfg.insert("Entrypoint".to_owned(), json!(spec.entrypoint));
    }
    if !spec.cmd.is_empty() {
        cfg.insert("Cmd".to_owned(), json!(spec.cmd));
    }
    if !spec.env.is_empty() {
        let mut merged_env: BTreeMap<String, String> = BTreeMap::new();
        if let Some(arr) = cfg.get("Env").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if let Some((k, v)) = s.split_once('=') {
                        merged_env.insert(k.to_owned(), v.to_owned());
                    }
                }
            }
        }
        for (k, v) in &spec.env {
            merged_env.insert(k.clone(), v.clone());
        }
        let env_vec: Vec<String> = merged_env
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        cfg.insert("Env".to_owned(), json!(env_vec));
    }
    if let Some(wd) = &spec.workdir {
        cfg.insert("WorkingDir".to_owned(), json!(wd));
    }
    if let Some(user) = &spec.user {
        cfg.insert("User".to_owned(), json!(user));
    }
    if !spec.labels.is_empty() {
        let mut merged_labels: BTreeMap<String, String> = BTreeMap::new();
        if let Some(obj) = cfg.get("Labels").and_then(|v| v.as_object()) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    merged_labels.insert(k.clone(), s.to_owned());
                }
            }
        }
        for (k, v) in &spec.labels {
            merged_labels.insert(k.clone(), v.clone());
        }
        cfg.insert("Labels".to_owned(), json!(merged_labels));
    }
    if !spec.exposed_ports.is_empty() {
        let mut ports: Map<String, Value> = cfg
            .get("ExposedPorts")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        for p in &spec.exposed_ports {
            ports.insert(p.clone(), json!({}));
        }
        cfg.insert("ExposedPorts".to_owned(), Value::Object(ports));
    }

    let image_config = json!({
        "architecture": spec.arch,
        "os": spec.os,
        "created": EPOCH_RFC3339,
        "config": Value::Object(cfg),
        "rootfs": {
            "type": "layers",
            "diff_ids": all_diff_ids,
        },
        "history": all_history,
    });
    let config_bytes = serde_json::to_vec(&image_config)
        .map_err(|e| format!("serializing OCI config JSON: {e}"))?;
    let config_hex = Digest::of(&config_bytes).to_hex();
    let config_len = config_bytes.len() as u64;
    all_blobs.insert(config_hex.clone(), config_bytes);

    // 5. Build OCI image manifest JSON.
    let image_manifest = json!({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST_MEDIA_TYPE,
        "config": {
            "mediaType": OCI_CONFIG_MEDIA_TYPE,
            "digest": format!("sha256:{config_hex}"),
            "size": config_len,
        },
        "layers": all_layers,
    });
    let manifest_bytes = serde_json::to_vec(&image_manifest)
        .map_err(|e| format!("serializing OCI manifest JSON: {e}"))?;
    let manifest_hex = Digest::of(&manifest_bytes).to_hex();
    let manifest_len = manifest_bytes.len() as u64;
    all_blobs.insert(manifest_hex.clone(), manifest_bytes);

    // 6. Build `oci-layout`, `index.json`, and Docker-compatible `manifest.json`.
    let oci_layout_bytes = serde_json::to_vec(&json!({ "imageLayoutVersion": "1.0.0" }))
        .map_err(|e| format!("serializing oci-layout: {e}"))?;

    let mut manifest_desc = Map::new();
    manifest_desc.insert("mediaType".to_owned(), json!(OCI_MANIFEST_MEDIA_TYPE));
    manifest_desc.insert("digest".to_owned(), json!(format!("sha256:{manifest_hex}")));
    manifest_desc.insert("size".to_owned(), json!(manifest_len));
    if let Some(tag) = &spec.tag {
        manifest_desc.insert(
            "annotations".to_owned(),
            json!({ "org.opencontainers.image.ref.name": tag }),
        );
    }
    let index_json = json!({
        "schemaVersion": 2,
        "mediaType": OCI_INDEX_MEDIA_TYPE,
        "manifests": [Value::Object(manifest_desc)],
    });
    let index_bytes =
        serde_json::to_vec(&index_json).map_err(|e| format!("serializing index.json: {e}"))?;

    let docker_layers: Vec<String> = all_layers
        .iter()
        .filter_map(|l| {
            l.get("digest")
                .and_then(|d| d.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(|hex| format!("blobs/sha256/{hex}"))
        })
        .collect();
    let repo_tags: Vec<String> = spec.tag.iter().cloned().collect();
    let docker_manifest_bytes = serde_json::to_vec(&json!([{
        "Config": format!("blobs/sha256/{config_hex}"),
        "RepoTags": repo_tags,
        "Layers": docker_layers,
    }]))
    .map_err(|e| format!("serializing Docker manifest.json: {e}"))?;

    // 7. Pack outer deterministic OCI archive tarball directly into CAS.
    let mut outer = TarWriter::new();
    outer.append_dir("blobs", 0o755)?;
    outer.append_dir("blobs/sha256", 0o755)?;
    for (hex, blob) in &all_blobs {
        outer.append_file(&format!("blobs/sha256/{hex}"), blob, 0o644)?;
    }
    outer.append_file("index.json", &index_bytes, 0o644)?;
    outer.append_file("manifest.json", &docker_manifest_bytes, 0o644)?;
    outer.append_file("oci-layout", &oci_layout_bytes, 0o644)?;

    let archive_bytes = outer.finish();
    cas.put(&archive_bytes)
        .map_err(|e| format!("storing OCI tarball in CAS: {e}"))
}

fn load_base_oci_tar(
    tar_bytes: &[u8],
    blobs: &mut BTreeMap<String, Vec<u8>>,
    layers: &mut Vec<Value>,
    diff_ids: &mut Vec<String>,
    history: &mut Vec<Value>,
    config_obj: &mut Map<String, Value>,
) -> Result<(), String> {
    let entries = read_tar_entries(tar_bytes)?;
    let index_raw = entries
        .get("index.json")
        .ok_or_else(|| "base OCI tarball is missing `index.json`".to_owned())?;
    let index: Value = serde_json::from_slice(index_raw)
        .map_err(|e| format!("parsing base OCI `index.json`: {e}"))?;
    let manifest_digest = index
        .get("manifests")
        .and_then(|m| m.as_array())
        .and_then(|arr| arr.first())
        .and_then(|d| d.get("digest"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or_else(|| "base OCI `index.json` has no sha256 manifest descriptor".to_owned())?;

    let manifest_raw = entries
        .get(&format!("blobs/sha256/{manifest_digest}"))
        .ok_or_else(|| format!("base OCI tarball missing manifest blob `{manifest_digest}`"))?;
    let manifest: Value = serde_json::from_slice(manifest_raw)
        .map_err(|e| format!("parsing base OCI manifest: {e}"))?;

    let config_digest = manifest
        .get("config")
        .and_then(|c| c.get("digest"))
        .and_then(|d| d.as_str())
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or_else(|| "base OCI manifest missing sha256 config descriptor".to_owned())?;
    let config_raw = entries
        .get(&format!("blobs/sha256/{config_digest}"))
        .ok_or_else(|| format!("base OCI tarball missing config blob `{config_digest}`"))?;
    let config: Value =
        serde_json::from_slice(config_raw).map_err(|e| format!("parsing base OCI config: {e}"))?;

    if let Some(obj) = config.get("config").and_then(|c| c.as_object()) {
        *config_obj = obj.clone();
    }
    if let Some(arr) = config
        .get("rootfs")
        .and_then(|r| r.get("diff_ids"))
        .and_then(|d| d.as_array())
    {
        for item in arr {
            if let Some(s) = item.as_str() {
                diff_ids.push(s.to_owned());
            }
        }
    }
    if let Some(arr) = config.get("history").and_then(|h| h.as_array()) {
        history.extend(arr.iter().cloned());
    }
    if let Some(arr) = manifest.get("layers").and_then(|l| l.as_array()) {
        for layer in arr {
            let hex = layer
                .get("digest")
                .and_then(|d| d.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .ok_or_else(|| "base OCI layer missing sha256 digest".to_owned())?;
            let blob = entries
                .get(&format!("blobs/sha256/{hex}"))
                .ok_or_else(|| format!("base OCI tarball missing layer blob `{hex}`"))?;
            blobs.insert(hex.to_owned(), blob.clone());
            layers.push(layer.clone());
        }
    }
    Ok(())
}

fn normalize_tar_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    raw.trim_start_matches("./").trim_matches('/').to_owned()
}

// ---------------------------------------------------------------------------
// Pure-Rust deterministic POSIX USTAR + PAX tar writer & reader
// ---------------------------------------------------------------------------

struct TarWriter {
    buf: Vec<u8>,
}

impl TarWriter {
    fn new() -> Self {
        TarWriter { buf: Vec::new() }
    }

    fn append_dir(&mut self, path: &str, mode: u32) -> Result<(), String> {
        let dir_path = if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        };
        self.write_entry(&dir_path, b'5', mode, &[], "")
    }

    fn append_file(&mut self, path: &str, data: &[u8], mode: u32) -> Result<(), String> {
        self.write_entry(path, b'0', mode, data, "")
    }

    fn append_symlink(&mut self, path: &str, target: &str) -> Result<(), String> {
        self.write_entry(path, b'2', 0o777, &[], target)
    }

    fn write_entry(
        &mut self,
        path: &str,
        typeflag: u8,
        mode: u32,
        data: &[u8],
        linkname: &str,
    ) -> Result<(), String> {
        // Emit PAX extended header when path or linkname exceeds USTAR 100-byte limit
        // or contains non-ASCII bytes.
        let needs_pax =
            path.len() > 100 || linkname.len() > 100 || !path.is_ascii() || !linkname.is_ascii();
        if needs_pax {
            let mut pax = Vec::new();
            if path.len() > 100 || !path.is_ascii() {
                append_pax_record(&mut pax, "path", path);
            }
            if linkname.len() > 100 || !linkname.is_ascii() {
                append_pax_record(&mut pax, "linkpath", linkname);
            }
            let pax_name = format!("PaxHeader/{}", &path[..path.len().min(80)]);
            let hdr = build_ustar_header(&pax_name, b'x', 0o644, pax.len() as u64, "")?;
            self.buf.extend_from_slice(&hdr);
            self.buf.extend_from_slice(&pax);
            pad_512(&mut self.buf);
        }

        let short_name = if path.len() > 100 { &path[..100] } else { path };
        let short_link = if linkname.len() > 100 {
            &linkname[..100]
        } else {
            linkname
        };
        let hdr = build_ustar_header(short_name, typeflag, mode, data.len() as u64, short_link)?;
        self.buf.extend_from_slice(&hdr);
        if !data.is_empty() {
            self.buf.extend_from_slice(data);
            pad_512(&mut self.buf);
        }
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        self.buf.resize(self.buf.len() + 1024, 0);
        self.buf
    }
}

fn append_pax_record(out: &mut Vec<u8>, key: &str, val: &str) {
    let body = format!(" {key}={val}\n");
    // Iterate to exact decimal length including the length prefix itself.
    let mut len = body.len() + 1;
    loop {
        let s = format!("{len}{body}");
        if s.len() == len {
            out.extend_from_slice(s.as_bytes());
            return;
        }
        len = s.len();
    }
}

fn build_ustar_header(
    name: &str,
    typeflag: u8,
    mode: u32,
    size: u64,
    linkname: &str,
) -> Result<[u8; 512], String> {
    let mut h = [0u8; 512];
    let name_bytes = name.as_bytes();
    let copy_len = name_bytes.len().min(100);
    h[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
    write_octal(&mut h[100..108], u64::from(mode & 0o7777));
    write_octal(&mut h[108..116], 0); // uid
    write_octal(&mut h[116..124], 0); // gid
    write_size(&mut h[124..136], size);
    write_octal(&mut h[136..148], 0); // mtime = 0 (1970-01-01T00:00:00Z)
    h[148..156].fill(b' ');
    h[156] = typeflag;
    let link_bytes = linkname.as_bytes();
    let link_len = link_bytes.len().min(100);
    h[157..157 + link_len].copy_from_slice(&link_bytes[..link_len]);
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    write_octal(&mut h[329..337], 0);
    write_octal(&mut h[337..345], 0);

    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(chk.as_bytes());
    Ok(h)
}

fn write_octal(slot: &mut [u8], val: u64) {
    let digits = slot.len() - 1;
    let s = format!("{val:0width$o}", width = digits);
    let bytes = s.as_bytes();
    let start = bytes.len().saturating_sub(digits);
    slot[..digits].copy_from_slice(&bytes[start..]);
    slot[digits] = 0;
}

fn write_size(slot: &mut [u8], size: u64) {
    if size < (1u64 << 33) {
        write_octal(slot, size);
    } else {
        // GNU/POSIX base-256 encoding for sizes >= 8 GiB.
        slot[0] = 0x80;
        let be = size.to_be_bytes();
        slot[4..12].copy_from_slice(&be);
    }
}

fn pad_512(buf: &mut Vec<u8>) {
    let rem = buf.len() % 512;
    if rem != 0 {
        buf.resize(buf.len() + (512 - rem), 0);
    }
}

/// Minimal pure-Rust tar reader extracting regular file entries by normalized path.
pub(crate) fn read_tar_entries(tar: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut out = BTreeMap::new();
    let mut offset = 0usize;
    let mut pax_path: Option<String> = None;
    let mut gnu_long_name: Option<String> = None;

    while offset + 512 <= tar.len() {
        let hdr = &tar[offset..offset + 512];
        offset += 512;
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = hdr[156];
        let size = parse_tar_size(&hdr[124..136])? as usize;
        let padded = (size + 511) & !511;
        if offset + size > tar.len() {
            return Err("truncated tar archive".to_owned());
        }
        let data = &tar[offset..offset + size];
        offset = (offset + padded).min(tar.len());

        match typeflag {
            b'x' => {
                // PAX extended header for next entry.
                if let Ok(text) = std::str::from_utf8(data) {
                    for line in text.lines() {
                        if let Some((_, rest)) = line.split_once(' ') {
                            if let Some(val) = rest.strip_prefix("path=") {
                                pax_path = Some(val.to_owned());
                            }
                        }
                    }
                }
            }
            b'L' => {
                // GNU LongName.
                let s = String::from_utf8_lossy(data)
                    .trim_end_matches('\0')
                    .to_owned();
                gnu_long_name = Some(s);
            }
            b'0' | 0 => {
                let raw_name = pax_path
                    .take()
                    .or_else(|| gnu_long_name.take())
                    .unwrap_or_else(|| {
                        let name = cstr(&hdr[0..100]);
                        let prefix = cstr(&hdr[345..500]);
                        if prefix.is_empty() {
                            name
                        } else {
                            format!("{prefix}/{name}")
                        }
                    });
                let norm = raw_name
                    .trim_start_matches("./")
                    .trim_matches('/')
                    .to_owned();
                if !norm.is_empty() {
                    out.insert(norm, data.to_vec());
                }
            }
            _ => {
                pax_path = None;
                gnu_long_name = None;
            }
        }
    }
    Ok(out)
}

fn cstr(slice: &[u8]) -> String {
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

fn parse_tar_size(field: &[u8]) -> Result<u64, String> {
    if field[0] & 0x80 != 0 {
        let mut val: u64 = 0;
        for &b in &field[1..] {
            val = (val << 8) | u64::from(b);
        }
        return Ok(val);
    }
    let s = cstr(field);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(trimmed, 8).map_err(|e| format!("invalid tar octal size {trimmed:?}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn builds_deterministic_oci_tarball_and_supports_base_layering() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path().join("cas")).unwrap();
        let base_file = cas.put(b"base-lib").unwrap();
        let app_bin = cas.put(b"#!/bin/sh\necho hi\n").unwrap();

        // Build base OCI image.
        let base_spec = OciImageSpec {
            os: "linux".to_owned(),
            arch: "amd64".to_owned(),
            tag: Some("base:v1".to_owned()),
            base_input: None,
            entrypoint: vec![],
            cmd: vec!["/bin/sh".to_owned()],
            env: BTreeMap::from([("BASE".to_owned(), "1".to_owned())]),
            workdir: Some("/app".to_owned()),
            user: None,
            labels: BTreeMap::from([("org.base".to_owned(), "yes".to_owned())]),
            exposed_ports: vec![],
        };
        let base_action = Action::builder("base", Vec::<String>::new())
            .source_input("lib", "usr/lib/base.txt", base_file)
            .output("img", "base.oci.tar")
            .oci_image(base_spec.clone())
            .build();
        let d1 = build_oci_image(&base_spec, &base_action, &cas).unwrap();
        let d2 = build_oci_image(&base_spec, &base_action, &cas).unwrap();
        assert_eq!(
            d1, d2,
            "OCI image build must be byte-for-byte deterministic"
        );

        // Layer app image on top of base image.
        let app_spec = OciImageSpec {
            os: "linux".to_owned(),
            arch: "amd64".to_owned(),
            tag: Some("myapp:latest".to_owned()),
            base_input: Some("base".to_owned()),
            entrypoint: vec!["/usr/local/bin/app".to_owned()],
            cmd: vec!["--serve".to_owned()],
            env: BTreeMap::from([("PORT".to_owned(), "8080".to_owned())]),
            workdir: None,
            user: Some("1000:1000".to_owned()),
            labels: BTreeMap::from([("org.app".to_owned(), "polyglot".to_owned())]),
            exposed_ports: vec!["8080/tcp".to_owned()],
        };
        let app_action = Action::builder("app", Vec::<String>::new())
            .source_input("base", ".anneal-oci-base/base.oci.tar", d1)
            .data_executable_input("bin", "usr/local/bin/app", InputSource::Blob(app_bin))
            .output("img", "app.oci.tar")
            .oci_image(app_spec.clone())
            .build();
        let app_digest = build_oci_image(&app_spec, &app_action, &cas).unwrap();
        let app_tar = cas.get(&app_digest).unwrap().unwrap();
        let entries = read_tar_entries(&app_tar).unwrap();

        assert!(entries.contains_key("oci-layout"));
        assert!(entries.contains_key("index.json"));
        assert!(entries.contains_key("manifest.json"));

        let index: Value = serde_json::from_slice(&entries["index.json"]).unwrap();
        let m_hex = index["manifests"][0]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        assert_eq!(
            index["manifests"][0]["annotations"]["org.opencontainers.image.ref.name"],
            "myapp:latest"
        );

        let manifest: Value =
            serde_json::from_slice(&entries[&format!("blobs/sha256/{m_hex}")]).unwrap();
        assert_eq!(manifest["layers"].as_array().unwrap().len(), 2);

        let c_hex = manifest["config"]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        let cfg: Value =
            serde_json::from_slice(&entries[&format!("blobs/sha256/{c_hex}")]).unwrap();
        assert_eq!(cfg["config"]["Entrypoint"], json!(["/usr/local/bin/app"]));
        assert_eq!(cfg["config"]["WorkingDir"], json!("/app"));
        assert_eq!(cfg["config"]["Env"], json!(["BASE=1", "PORT=8080"]));
        assert_eq!(cfg["config"]["Labels"]["org.base"], "yes");
        assert_eq!(cfg["config"]["Labels"]["org.app"], "polyglot");
        assert_eq!(cfg["rootfs"]["diff_ids"].as_array().unwrap().len(), 2);

        // Decompress top layer and verify executable file exists inside it.
        let top_layer_hex = manifest["layers"][1]["digest"]
            .as_str()
            .unwrap()
            .strip_prefix("sha256:")
            .unwrap();
        let mut decoder =
            flate2::read::GzDecoder::new(&entries[&format!("blobs/sha256/{top_layer_hex}")][..]);
        let mut raw_layer = Vec::new();
        decoder.read_to_end(&mut raw_layer).unwrap();
        let layer_files = read_tar_entries(&raw_layer).unwrap();
        assert_eq!(layer_files["usr/local/bin/app"], b"#!/bin/sh\necho hi\n");
    }
}
