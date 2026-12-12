//! Built-in, deterministic pure-Rust `.zip` extractor.
//!
//! Runs purely in-process over a declared CAS archive blob input (zero
//! subprocesses, zero host `unzip` dependency, zero host filesystem reads) and
//! emits a canonical `anneal-tree-v1` manifest directly into the CAS.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use anneal_action::{Action, InputSource, ZipExtractSpec};
use anneal_cas::Cas;
use anneal_core::Digest;
use anneal_snapshot::tree::{store_manifest, TreeEntry, TreeEntryKind};
use flate2::read::DeflateDecoder;
use flate2::Crc;

const SIG_LOCAL_HEADER: u32 = 0x0403_4b50;
const SIG_CENTRAL_DIR: u32 = 0x0201_4b50;
const SIG_EOCD: u32 = 0x0605_4b50;
const SIG_ZIP64_LOCATOR: u32 = 0x0706_4b50;
const SIG_ZIP64_EOCD: u32 = 0x0606_4b50;

const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Extract a `.zip` archive declared in `action` into a canonical CAS tree
/// manifest and return the manifest's [`Digest`].
pub(crate) fn extract_zip_tree(
    spec: &ZipExtractSpec,
    action: &Action,
    cas: &Cas,
) -> Result<Digest, String> {
    let input = action
        .inputs()
        .get(&spec.input_name)
        .ok_or_else(|| format!("zip_extract: missing archive input `{}`", spec.input_name))?;
    let InputSource::Blob(blob_digest) = input.source else {
        return Err(format!(
            "zip_extract: archive input `{}` was not resolved to a CAS blob",
            spec.input_name
        ));
    };
    let archive = cas
        .get(&blob_digest)
        .map_err(|e| format!("zip_extract: reading archive blob {blob_digest}: {e}"))?
        .ok_or_else(|| format!("zip_extract: archive blob {blob_digest} missing from CAS"))?;

    extract_zip_bytes(&archive, spec.strip_prefix.as_deref(), cas)
}

fn extract_zip_bytes(data: &[u8], strip_prefix: Option<&str>, cas: &Cas) -> Result<Digest, String> {
    let (cd_offset, cd_size, total_entries) = find_central_directory(data)?;
    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| "zip_extract: central directory size overflow".to_owned())?;
    let cd_start_usize = usize::try_from(cd_offset)
        .map_err(|_| "zip_extract: central directory offset out of range".to_owned())?;
    let cd_end_usize = usize::try_from(cd_end)
        .map_err(|_| "zip_extract: central directory end out of range".to_owned())?;
    if cd_end_usize > data.len() {
        return Err("zip_extract: central directory extends past end of archive".to_owned());
    }

    let prefix_path = strip_prefix.map(Path::new);
    let mut matched_prefix = prefix_path.is_none();
    let mut entries: BTreeMap<PathBuf, TreeEntryKind> = BTreeMap::new();
    let mut total_uncompressed: u64 = 0;

    let mut pos = cd_start_usize;
    for idx in 0..total_entries {
        if pos + 46 > cd_end_usize {
            return Err(format!(
                "zip_extract: truncated central directory entry {idx}"
            ));
        }
        if read_u32(data, pos) != SIG_CENTRAL_DIR {
            return Err(format!(
                "zip_extract: invalid central directory signature at entry {idx}"
            ));
        }
        let version_made_by = read_u16(data, pos + 4);
        let flags = read_u16(data, pos + 8);
        let method = read_u16(data, pos + 10);
        let expected_crc = read_u32(data, pos + 16);
        let mut comp_size = u64::from(read_u32(data, pos + 20));
        let mut uncomp_size = u64::from(read_u32(data, pos + 24));
        let name_len = usize::from(read_u16(data, pos + 28));
        let extra_len = usize::from(read_u16(data, pos + 30));
        let comment_len = usize::from(read_u16(data, pos + 32));
        let ext_attrs = read_u32(data, pos + 38);
        let mut local_offset = u64::from(read_u32(data, pos + 42));

        let name_start = pos + 46;
        let extra_start = name_start + name_len;
        let next_pos = extra_start + extra_len + comment_len;
        if next_pos > cd_end_usize {
            return Err(format!(
                "zip_extract: central directory entry {idx} overflows directory bounds"
            ));
        }

        let raw_name = std::str::from_utf8(&data[name_start..extra_start])
            .map_err(|_| format!("zip_extract: entry {idx} path is not valid UTF-8"))?;

        // Resolve ZIP64 extra field (header ID 0x0001) when 32-bit sentinels are set.
        if uncomp_size == 0xffff_ffff || comp_size == 0xffff_ffff || local_offset == 0xffff_ffff {
            apply_zip64_extra(
                &data[extra_start..extra_start + extra_len],
                &mut uncomp_size,
                &mut comp_size,
                &mut local_offset,
            )?;
        }
        pos = next_pos;

        if flags & 0x0001 != 0 {
            return Err(format!(
                "zip_extract: encrypted entry `{raw_name}` is not supported"
            ));
        }

        let unix_made = (version_made_by >> 8) == 3;
        let unix_mode = if unix_made { ext_attrs >> 16 } else { 0 };
        let is_dir_entry = raw_name.ends_with('/')
            || raw_name.ends_with('\\')
            || (unix_made && (unix_mode & 0o17_0000) == 0o04_0000);
        let is_symlink = unix_made && (unix_mode & 0o17_0000) == 0o12_0000;

        let clean_path = sanitize_zip_path(raw_name)?;
        let rel_path = match prefix_path {
            Some(prefix) => {
                if clean_path == prefix && is_dir_entry {
                    matched_prefix = true;
                    continue;
                }
                match clean_path.strip_prefix(prefix) {
                    Ok(stripped) if !stripped.as_os_str().is_empty() => {
                        matched_prefix = true;
                        stripped.to_path_buf()
                    }
                    _ => continue,
                }
            }
            None => clean_path,
        };

        // Ensure parent directory entries exist in the manifest (matches `tree::capture`).
        ensure_parent_dirs(&rel_path, &mut entries);

        if is_dir_entry {
            entries.entry(rel_path).or_insert(TreeEntryKind::Dir);
            continue;
        }

        if uncomp_size > MAX_ENTRY_BYTES {
            return Err(format!(
                "zip_extract: entry `{raw_name}` exceeds maximum entry size ({MAX_ENTRY_BYTES} bytes)"
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(uncomp_size)
            .filter(|&t| t <= MAX_TOTAL_BYTES)
            .ok_or_else(|| {
                format!(
                    "zip_extract: archive exceeds maximum extracted size ({MAX_TOTAL_BYTES} bytes)"
                )
            })?;

        let raw_bytes = read_entry_payload(
            data,
            local_offset,
            comp_size,
            uncomp_size,
            method,
            expected_crc,
            raw_name,
        )?;

        if is_symlink {
            let target = String::from_utf8(raw_bytes).map_err(|_| {
                format!("zip_extract: symlink entry `{raw_name}` target is not valid UTF-8")
            })?;
            entries.insert(rel_path, TreeEntryKind::Symlink(target));
        } else {
            let digest = cas
                .put(&raw_bytes)
                .map_err(|e| format!("zip_extract: writing `{raw_name}` to CAS: {e}"))?;
            let executable = unix_made && (unix_mode & 0o111) != 0;
            entries.insert(rel_path, TreeEntryKind::File { digest, executable });
        }
    }

    if let Some(prefix) = strip_prefix {
        if !matched_prefix {
            return Err(format!(
                "zip_extract: `strip_prefix` `{prefix}` did not match any entry in the archive"
            ));
        }
    }

    let manifest_entries: Vec<TreeEntry> = entries
        .into_iter()
        .map(|(path, kind)| TreeEntry { path, kind })
        .collect();
    store_manifest(cas, manifest_entries)
        .map_err(|e| format!("zip_extract: storing tree manifest in CAS: {e}"))
}

fn find_central_directory(data: &[u8]) -> Result<(u64, u64, u64), String> {
    if data.len() < 22 {
        return Err("zip_extract: archive is too small to be a valid ZIP file".to_owned());
    }
    let min_pos = data.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_pos..=data.len() - 22).rev() {
        if read_u32(data, pos) == SIG_EOCD {
            let comment_len = usize::from(read_u16(data, pos + 20));
            if pos + 22 + comment_len == data.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| {
        "zip_extract: end-of-central-directory record not found (not a valid ZIP archive)"
            .to_owned()
    })?;

    let entries_16 = read_u16(data, eocd + 10);
    let cd_size_32 = read_u32(data, eocd + 12);
    let cd_offset_32 = read_u32(data, eocd + 16);

    if entries_16 == 0xffff || cd_size_32 == 0xffff_ffff || cd_offset_32 == 0xffff_ffff {
        if eocd < 20 || read_u32(data, eocd - 20) != SIG_ZIP64_LOCATOR {
            return Err("zip_extract: ZIP64 EOCD locator missing".to_owned());
        }
        let z64_off = usize::try_from(read_u64(data, eocd - 12))
            .map_err(|_| "zip_extract: ZIP64 EOCD offset out of range".to_owned())?;
        if z64_off + 56 > data.len() || read_u32(data, z64_off) != SIG_ZIP64_EOCD {
            return Err("zip_extract: invalid ZIP64 EOCD record".to_owned());
        }
        let total_entries = read_u64(data, z64_off + 32);
        let cd_size = read_u64(data, z64_off + 40);
        let cd_offset = read_u64(data, z64_off + 48);
        return Ok((cd_offset, cd_size, total_entries));
    }

    Ok((
        u64::from(cd_offset_32),
        u64::from(cd_size_32),
        u64::from(entries_16),
    ))
}

fn apply_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    local_offset: &mut u64,
) -> Result<(), String> {
    let mut i = 0;
    while i + 4 <= extra.len() {
        let header_id = read_u16(extra, i);
        let field_size = usize::from(read_u16(extra, i + 2));
        let start = i + 4;
        let end = start + field_size;
        if end > extra.len() {
            return Err("zip_extract: malformed extra field in central directory".to_owned());
        }
        if header_id == 0x0001 {
            let mut cursor = start;
            if *uncomp_size == 0xffff_ffff {
                if cursor + 8 > end {
                    return Err("zip_extract: truncated ZIP64 uncompressed size".to_owned());
                }
                *uncomp_size = read_u64(extra, cursor);
                cursor += 8;
            }
            if *comp_size == 0xffff_ffff {
                if cursor + 8 > end {
                    return Err("zip_extract: truncated ZIP64 compressed size".to_owned());
                }
                *comp_size = read_u64(extra, cursor);
                cursor += 8;
            }
            if *local_offset == 0xffff_ffff {
                if cursor + 8 > end {
                    return Err("zip_extract: truncated ZIP64 local header offset".to_owned());
                }
                *local_offset = read_u64(extra, cursor);
            }
            return Ok(());
        }
        i = end;
    }
    Err("zip_extract: missing ZIP64 extra field for 64-bit entry".to_owned())
}

fn read_entry_payload(
    data: &[u8],
    local_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    method: u16,
    expected_crc: u32,
    raw_name: &str,
) -> Result<Vec<u8>, String> {
    let lh = usize::try_from(local_offset)
        .map_err(|_| format!("zip_extract: local header offset out of range for `{raw_name}`"))?;
    if lh + 30 > data.len() || read_u32(data, lh) != SIG_LOCAL_HEADER {
        return Err(format!(
            "zip_extract: invalid local file header for `{raw_name}`"
        ));
    }
    let lh_name_len = usize::from(read_u16(data, lh + 26));
    let lh_extra_len = usize::from(read_u16(data, lh + 28));
    let payload_start = lh
        .checked_add(30)
        .and_then(|v| v.checked_add(lh_name_len))
        .and_then(|v| v.checked_add(lh_extra_len))
        .ok_or_else(|| format!("zip_extract: local header overflow for `{raw_name}`"))?;
    let comp_len = usize::try_from(comp_size)
        .map_err(|_| format!("zip_extract: compressed size out of range for `{raw_name}`"))?;
    let payload_end = payload_start
        .checked_add(comp_len)
        .ok_or_else(|| format!("zip_extract: payload end overflow for `{raw_name}`"))?;
    if payload_end > data.len() {
        return Err(format!(
            "zip_extract: compressed payload for `{raw_name}` extends past end of archive"
        ));
    }
    let compressed = &data[payload_start..payload_end];

    let out = match method {
        0 => {
            if comp_size != uncomp_size {
                return Err(format!(
                    "zip_extract: stored entry `{raw_name}` has mismatched sizes ({comp_size} vs {uncomp_size})"
                ));
            }
            compressed.to_vec()
        }
        8 => {
            let mut decoder = DeflateDecoder::new(compressed).take(uncomp_size + 1);
            let mut buf =
                Vec::with_capacity(usize::try_from(uncomp_size).unwrap_or(0).min(1 << 20));
            decoder
                .read_to_end(&mut buf)
                .map_err(|e| format!("zip_extract: deflating `{raw_name}` failed: {e}"))?;
            if buf.len() as u64 != uncomp_size {
                return Err(format!(
                    "zip_extract: entry `{raw_name}` decompressed to {} bytes, expected {uncomp_size}",
                    buf.len()
                ));
            }
            buf
        }
        other => {
            return Err(format!(
                "zip_extract: unsupported compression method {other} for `{raw_name}` (only Store and Deflate are supported)"
            ));
        }
    };

    let mut crc = Crc::new();
    crc.update(&out);
    if crc.sum() != expected_crc {
        return Err(format!(
            "zip_extract: CRC-32 mismatch for `{raw_name}` (got {:#010x}, expected {expected_crc:#010x})",
            crc.sum()
        ));
    }
    Ok(out)
}

fn sanitize_zip_path(raw: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err(format!("zip_extract: entry path `{raw}` contains NUL byte"));
    }
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(format!("zip_extract: empty entry path `{raw}`"));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Err(format!(
            "zip_extract: absolute entry path `{raw}` is forbidden"
        ));
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "zip_extract: unsafe entry path `{raw}` escapes archive root"
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("zip_extract: empty normalized entry path `{raw}`"));
    }
    Ok(clean)
}

fn ensure_parent_dirs(rel: &Path, entries: &mut BTreeMap<PathBuf, TreeEntryKind>) {
    let mut cur = rel.parent();
    let mut parents = Vec::new();
    while let Some(p) = cur {
        if p.as_os_str().is_empty() {
            break;
        }
        parents.push(p.to_path_buf());
        cur = p.parent();
    }
    for parent in parents.into_iter().rev() {
        entries.entry(parent).or_insert(TreeEntryKind::Dir);
    }
}

fn read_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn read_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
        data[offset + 4],
        data[offset + 5],
        data[offset + 6],
        data[offset + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_snapshot::tree::decode_manifest;
    use flate2::write::DeflateEncoder;
    use flate2::Compression;
    use std::io::Write;

    struct ZipBuilder {
        buf: Vec<u8>,
        central: Vec<u8>,
        count: u16,
    }

    impl ZipBuilder {
        fn new() -> Self {
            ZipBuilder {
                buf: Vec::new(),
                central: Vec::new(),
                count: 0,
            }
        }

        fn add_entry(&mut self, name: &str, payload: &[u8], deflate: bool, unix_mode: u32) {
            let local_offset = self.buf.len() as u32;
            let mut crc = Crc::new();
            crc.update(payload);
            let crc_sum = crc.sum();

            let (method, compressed) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(payload).unwrap();
                (8u16, enc.finish().unwrap())
            } else {
                (0u16, payload.to_vec())
            };

            // Local file header.
            self.buf.extend_from_slice(&SIG_LOCAL_HEADER.to_le_bytes());
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            self.buf.extend_from_slice(&method.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
            self.buf.extend_from_slice(&crc_sum.to_le_bytes());
            self.buf
                .extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            self.buf
                .extend_from_slice(&(payload.len() as u32).to_le_bytes());
            self.buf
                .extend_from_slice(&(name.len() as u16).to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(name.as_bytes());
            self.buf.extend_from_slice(&compressed);

            // Central directory header (Unix made_by = 3 << 8 | 20).
            self.central
                .extend_from_slice(&SIG_CENTRAL_DIR.to_le_bytes());
            self.central
                .extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
            self.central.extend_from_slice(&20u16.to_le_bytes());
            self.central.extend_from_slice(&0u16.to_le_bytes());
            self.central.extend_from_slice(&method.to_le_bytes());
            self.central.extend_from_slice(&0u16.to_le_bytes());
            self.central.extend_from_slice(&0u16.to_le_bytes());
            self.central.extend_from_slice(&crc_sum.to_le_bytes());
            self.central
                .extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            self.central
                .extend_from_slice(&(payload.len() as u32).to_le_bytes());
            self.central
                .extend_from_slice(&(name.len() as u16).to_le_bytes());
            self.central.extend_from_slice(&0u16.to_le_bytes()); // extra
            self.central.extend_from_slice(&0u16.to_le_bytes()); // comment
            self.central.extend_from_slice(&0u16.to_le_bytes()); // disk
            self.central.extend_from_slice(&0u16.to_le_bytes()); // int attrs
            self.central
                .extend_from_slice(&(unix_mode << 16).to_le_bytes());
            self.central.extend_from_slice(&local_offset.to_le_bytes());
            self.central.extend_from_slice(name.as_bytes());

            self.count += 1;
        }

        fn finish(mut self) -> Vec<u8> {
            let cd_offset = self.buf.len() as u32;
            let cd_size = self.central.len() as u32;
            self.buf.extend_from_slice(&self.central);

            self.buf.extend_from_slice(&SIG_EOCD.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes());
            self.buf.extend_from_slice(&self.count.to_le_bytes());
            self.buf.extend_from_slice(&self.count.to_le_bytes());
            self.buf.extend_from_slice(&cd_size.to_le_bytes());
            self.buf.extend_from_slice(&cd_offset.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes());
            self.buf
        }
    }

    #[test]
    fn extracts_store_deflate_exec_symlink_and_strip_prefix() {
        let mut zb = ZipBuilder::new();
        zb.add_entry("pkg-1.0/", b"", false, 0o04_0755);
        zb.add_entry("pkg-1.0/README.txt", b"hello zip\n", false, 0o10_0644);
        zb.add_entry("pkg-1.0/bin/tool", b"#!/bin/sh\necho ok\n", true, 0o10_0755);
        zb.add_entry("pkg-1.0/bin/latest", b"tool", false, 0o12_0777);
        let bytes = zb.finish();

        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path()).unwrap();
        let digest = extract_zip_bytes(&bytes, Some("pkg-1.0"), &cas).unwrap();
        let entries = decode_manifest(&cas, &digest).unwrap();

        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].path, Path::new("README.txt"));
        assert!(matches!(
            entries[0].kind,
            TreeEntryKind::File {
                executable: false,
                ..
            }
        ));
        assert_eq!(entries[1].path, Path::new("bin"));
        assert_eq!(entries[1].kind, TreeEntryKind::Dir);
        assert_eq!(entries[2].path, Path::new("bin/latest"));
        assert_eq!(entries[2].kind, TreeEntryKind::Symlink("tool".to_owned()));
        assert_eq!(entries[3].path, Path::new("bin/tool"));
        match entries[3].kind {
            TreeEntryKind::File { digest, executable } => {
                assert!(executable);
                assert_eq!(cas.get(&digest).unwrap().unwrap(), b"#!/bin/sh\necho ok\n");
            }
            _ => panic!("expected executable file"),
        }
    }

    #[test]
    fn rejects_path_traversal_and_missing_strip_prefix() {
        let mut bad = ZipBuilder::new();
        bad.add_entry("../escape.txt", b"nope", false, 0o10_0644);
        let tmp = tempfile::tempdir().unwrap();
        let cas = Cas::open(tmp.path()).unwrap();
        let err = extract_zip_bytes(&bad.finish(), None, &cas).unwrap_err();
        assert!(err.contains("escapes archive root"), "{err}");

        let mut ok = ZipBuilder::new();
        ok.add_entry("actual/file.txt", b"hi", false, 0o10_0644);
        let err = extract_zip_bytes(&ok.finish(), Some("wrong-prefix"), &cas).unwrap_err();
        assert!(err.contains("did not match any entry"), "{err}");
    }
}
