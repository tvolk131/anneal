//! Built-in, deterministic pure-Rust `.zip` extractor.
//!
//! Runs purely in-process over a declared CAS archive blob input (zero
//! subprocesses, zero host `unzip` dependency, zero host filesystem reads) and
//! emits a canonical `anneal-tree-v1` manifest directly into the CAS.

use std::collections::btree_map::Entry;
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

const MAX_ENTRIES: u64 = 100_000;
const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;

struct CentralDirectory {
    offset: u64,
    size: u64,
    total_entries: u64,
    eocd_offset: usize,
}

struct EntryMeta<'a> {
    raw_name: &'a str,
    method: u16,
    expected_crc: u32,
    comp_size: u64,
    uncomp_size: u64,
    local_offset: u64,
}

struct ParsedEntry {
    kind: TreeEntryKind,
    size: u64,
    explicit: bool,
}

/// Inspect a `.zip` (or Python `.whl`) archive in memory without extracting it
/// or writing to the CAS.
///
/// Returns canonically normalized, sorted `(`[`TreeEntry`]`, byte_len)` pairs
/// where directory entries have length `0`, regular files carry their SHA-256
/// [`Digest`] and executable bit alongside their uncompressed byte length, and
/// symlinks carry their UTF-8 target alongside its byte length.
///
/// Rejects malformed ZIP structures, path traversal, duplicate paths, and path
/// conflicts (such as a file and a directory sharing a path).
pub fn inspect_zip(data: &[u8]) -> Result<Vec<(TreeEntry, u64)>, String> {
    parse_zip_entries(data, None, true, |_raw_name, bytes| Ok(Digest::of(bytes)))
}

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
    let entries = parse_zip_entries(data, strip_prefix, false, |raw_name, bytes| {
        cas.put(bytes)
            .map_err(|e| format!("zip_extract: writing `{raw_name}` to CAS: {e}"))
    })?;
    let manifest_entries: Vec<TreeEntry> = entries.into_iter().map(|(entry, _)| entry).collect();
    store_manifest(cas, manifest_entries)
        .map_err(|e| format!("zip_extract: storing tree manifest in CAS: {e}"))
}

fn parse_zip_entries<F>(
    data: &[u8],
    strip_prefix: Option<&str>,
    strict: bool,
    mut hash_file: F,
) -> Result<Vec<(TreeEntry, u64)>, String>
where
    F: FnMut(&str, &[u8]) -> Result<Digest, String>,
{
    let cd = find_central_directory(data, strict)?;
    if strict && cd.total_entries > MAX_ENTRIES {
        return Err(format!(
            "zip_extract: archive exceeds maximum entry count ({MAX_ENTRIES} entries)"
        ));
    }
    if cd.total_entries > cd.size / 46 {
        return Err(
            "zip_extract: central directory is truncated for declared entry count".to_owned(),
        );
    }
    let cd_end = cd
        .offset
        .checked_add(cd.size)
        .ok_or_else(|| "zip_extract: central directory size overflow".to_owned())?;
    let cd_start_usize = usize::try_from(cd.offset)
        .map_err(|_| "zip_extract: central directory offset out of range".to_owned())?;
    let cd_end_usize = usize::try_from(cd_end)
        .map_err(|_| "zip_extract: central directory end out of range".to_owned())?;
    if cd_end_usize > data.len() {
        return Err("zip_extract: central directory extends past end of archive".to_owned());
    }
    if strict && cd_end_usize > cd.eocd_offset {
        return Err("zip_extract: central directory overlaps EOCD record".to_owned());
    }

    let prefix_path = strip_prefix.map(Path::new);
    let mut matched_prefix = prefix_path.is_none();
    let mut entries: BTreeMap<PathBuf, ParsedEntry> = BTreeMap::new();
    let mut total_uncompressed: u64 = 0;

    let mut pos = cd_start_usize;
    for idx in 0..cd.total_entries {
        let name_start = pos
            .checked_add(46)
            .filter(|&end| end <= cd_end_usize)
            .ok_or_else(|| format!("zip_extract: truncated central directory entry {idx}"))?;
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

        let extra_start = name_start.checked_add(name_len).ok_or_else(|| {
            format!("zip_extract: central directory entry {idx} overflows directory bounds")
        })?;
        let comment_start = extra_start.checked_add(extra_len).ok_or_else(|| {
            format!("zip_extract: central directory entry {idx} overflows directory bounds")
        })?;
        let next_pos = comment_start.checked_add(comment_len).ok_or_else(|| {
            format!("zip_extract: central directory entry {idx} overflows directory bounds")
        })?;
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
                &data[extra_start..comment_start],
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
        if is_dir_entry && is_symlink {
            return Err(format!(
                "zip_extract: entry `{raw_name}` cannot be both a directory and a symlink"
            ));
        }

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
        if strict && (raw_name.len() > 4096 || rel_path.components().count() > 128) {
            return Err("ZIP member path exceeds inspection limit".into());
        }
        ensure_parent_dirs(&rel_path, &mut entries, strict)?;
        if strict && entries.len() >= MAX_ENTRIES as usize && !entries.contains_key(&rel_path) {
            return Err("ZIP exceeds inspection limit including parent directories".into());
        }

        let meta = EntryMeta {
            raw_name,
            method,
            expected_crc,
            comp_size,
            uncomp_size,
            local_offset,
        };

        if is_dir_entry {
            if strict {
                if uncomp_size != 0 {
                    return Err(format!(
                        "zip_extract: directory entry `{raw_name}` has non-zero uncompressed size ({uncomp_size} bytes)"
                    ));
                }
                let _ = read_entry_payload(data, &meta, cd_start_usize, true)?;
            }
            match entries.entry(rel_path) {
                Entry::Vacant(slot) => {
                    slot.insert(ParsedEntry {
                        kind: TreeEntryKind::Dir,
                        size: 0,
                        explicit: true,
                    });
                }
                Entry::Occupied(mut slot) => {
                    if matches!(slot.get().kind, TreeEntryKind::Dir) {
                        if strict && slot.get().explicit {
                            return Err(format!(
                                "zip_extract: duplicate directory entry `{}`",
                                slot.key().display()
                            ));
                        }
                        slot.get_mut().explicit = true;
                    } else if strict {
                        return Err(format!(
                            "zip_extract: directory entry `{}` conflicts with existing non-directory entry",
                            slot.key().display()
                        ));
                    }
                }
            }
            continue;
        }

        if let (true, Some(existing)) = (strict, entries.get(&rel_path)) {
            return Err(match existing.kind {
                TreeEntryKind::Dir => format!(
                    "zip_extract: entry `{}` conflicts with existing directory",
                    rel_path.display()
                ),
                _ => format!("zip_extract: duplicate entry path `{}`", rel_path.display()),
            });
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

        let raw_bytes = read_entry_payload(data, &meta, cd_start_usize, strict)?;

        if is_symlink {
            let target = String::from_utf8(raw_bytes).map_err(|_| {
                format!("zip_extract: symlink entry `{raw_name}` target is not valid UTF-8")
            })?;
            if strict && target.contains('\0') {
                return Err(format!(
                    "zip_extract: symlink entry `{raw_name}` target contains NUL byte"
                ));
            }
            let size = target.len() as u64;
            entries.insert(
                rel_path,
                ParsedEntry {
                    kind: TreeEntryKind::Symlink(target),
                    size,
                    explicit: true,
                },
            );
        } else {
            let size = raw_bytes.len() as u64;
            let digest = hash_file(raw_name, &raw_bytes)?;
            let executable = unix_made && (unix_mode & 0o111) != 0;
            entries.insert(
                rel_path,
                ParsedEntry {
                    kind: TreeEntryKind::File { digest, executable },
                    size,
                    explicit: true,
                },
            );
        }
    }

    if strict && pos != cd_end_usize {
        return Err("zip_extract: central directory has trailing unparsed bytes".to_owned());
    }

    if let Some(prefix) = strip_prefix {
        if !matched_prefix {
            return Err(format!(
                "zip_extract: `strip_prefix` `{prefix}` did not match any entry in the archive"
            ));
        }
    }

    Ok(entries
        .into_iter()
        .map(|(path, entry)| {
            (
                TreeEntry {
                    path,
                    kind: entry.kind,
                },
                entry.size,
            )
        })
        .collect())
}

fn find_central_directory(data: &[u8], strict: bool) -> Result<CentralDirectory, String> {
    if data.len() < 22 {
        return Err("zip_extract: archive is too small to be a valid ZIP file".to_owned());
    }
    let min_pos = data.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_pos..=data.len() - 22).rev() {
        if read_u32(data, pos) == SIG_EOCD {
            let comment_len = usize::from(read_u16(data, pos + 20));
            if pos.checked_add(22).and_then(|v| v.checked_add(comment_len)) == Some(data.len()) {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| {
        "zip_extract: end-of-central-directory record not found (not a valid ZIP archive)"
            .to_owned()
    })?;

    let disk_num = read_u16(data, eocd + 4);
    let cd_disk = read_u16(data, eocd + 6);
    let disk_entries_16 = read_u16(data, eocd + 8);
    let entries_16 = read_u16(data, eocd + 10);
    let cd_size_32 = read_u32(data, eocd + 12);
    let cd_offset_32 = read_u32(data, eocd + 16);

    if entries_16 == 0xffff
        || cd_size_32 == 0xffff_ffff
        || cd_offset_32 == 0xffff_ffff
        || (strict && (disk_num == 0xffff || cd_disk == 0xffff || disk_entries_16 == 0xffff))
    {
        if eocd < 20 || read_u32(data, eocd - 20) != SIG_ZIP64_LOCATOR {
            return Err("zip_extract: ZIP64 EOCD locator missing".to_owned());
        }
        let z64_off = usize::try_from(read_u64(data, eocd - 12))
            .map_err(|_| "zip_extract: ZIP64 EOCD offset out of range".to_owned())?;
        let z64_end = z64_off
            .checked_add(56)
            .ok_or_else(|| "zip_extract: ZIP64 EOCD offset overflow".to_owned())?;
        if z64_end > data.len() || read_u32(data, z64_off) != SIG_ZIP64_EOCD {
            return Err("zip_extract: invalid ZIP64 EOCD record".to_owned());
        }
        let z64_record_size = read_u64(data, z64_off + 4);
        let z64_disk = read_u32(data, z64_off + 16);
        let z64_cd_disk = read_u32(data, z64_off + 20);
        let z64_disk_entries = read_u64(data, z64_off + 24);
        let total_entries = read_u64(data, z64_off + 32);
        let cd_size = read_u64(data, z64_off + 40);
        let cd_offset = read_u64(data, z64_off + 48);
        if strict {
            if z64_record_size < 44 {
                return Err("zip_extract: invalid ZIP64 EOCD record size".to_owned());
            }
            if z64_end > eocd - 20 {
                return Err("zip_extract: ZIP64 EOCD overlaps locator".to_owned());
            }
            if z64_disk != 0 || z64_cd_disk != 0 || z64_disk_entries != total_entries {
                return Err("zip_extract: multi-disk ZIP64 archives are not supported".to_owned());
            }
        }
        return Ok(CentralDirectory {
            offset: cd_offset,
            size: cd_size,
            total_entries,
            eocd_offset: z64_off.min(eocd),
        });
    }

    if strict && (disk_num != 0 || cd_disk != 0 || disk_entries_16 != entries_16) {
        return Err("zip_extract: multi-disk ZIP archives are not supported".to_owned());
    }

    Ok(CentralDirectory {
        offset: u64::from(cd_offset_32),
        size: u64::from(cd_size_32),
        total_entries: u64::from(entries_16),
        eocd_offset: eocd,
    })
}

fn apply_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    local_offset: &mut u64,
) -> Result<(), String> {
    let mut i = 0;
    while extra.len().saturating_sub(i) >= 4 {
        let header_id = read_u16(extra, i);
        let field_size = usize::from(read_u16(extra, i + 2));
        let start = i + 4;
        let end = start
            .checked_add(field_size)
            .ok_or_else(|| "zip_extract: malformed extra field in central directory".to_owned())?;
        if end > extra.len() {
            return Err("zip_extract: malformed extra field in central directory".to_owned());
        }
        if header_id == 0x0001 {
            let mut cursor = start;
            if *uncomp_size == 0xffff_ffff {
                let next = cursor
                    .checked_add(8)
                    .ok_or_else(|| "zip_extract: truncated ZIP64 uncompressed size".to_owned())?;
                if next > end {
                    return Err("zip_extract: truncated ZIP64 uncompressed size".to_owned());
                }
                *uncomp_size = read_u64(extra, cursor);
                cursor = next;
            }
            if *comp_size == 0xffff_ffff {
                let next = cursor
                    .checked_add(8)
                    .ok_or_else(|| "zip_extract: truncated ZIP64 compressed size".to_owned())?;
                if next > end {
                    return Err("zip_extract: truncated ZIP64 compressed size".to_owned());
                }
                *comp_size = read_u64(extra, cursor);
                cursor = next;
            }
            if *local_offset == 0xffff_ffff {
                let next = cursor
                    .checked_add(8)
                    .ok_or_else(|| "zip_extract: truncated ZIP64 local header offset".to_owned())?;
                if next > end {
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
    entry: &EntryMeta<'_>,
    cd_start: usize,
    strict: bool,
) -> Result<Vec<u8>, String> {
    let raw_name = entry.raw_name;
    let lh = usize::try_from(entry.local_offset)
        .map_err(|_| format!("zip_extract: local header offset out of range for `{raw_name}`"))?;
    let lh_header_end = lh
        .checked_add(30)
        .ok_or_else(|| format!("zip_extract: local header overflow for `{raw_name}`"))?;
    if lh_header_end > data.len() || read_u32(data, lh) != SIG_LOCAL_HEADER {
        return Err(format!(
            "zip_extract: invalid local file header for `{raw_name}`"
        ));
    }
    if strict {
        let lh_flags = read_u16(data, lh + 6);
        if lh_flags & 0x0001 != 0 {
            return Err(format!(
                "zip_extract: encrypted entry `{raw_name}` is not supported"
            ));
        }
        let lh_method = read_u16(data, lh + 8);
        if lh_method != entry.method {
            return Err(format!(
                "zip_extract: local header compression method mismatch for `{raw_name}` ({lh_method} vs {})",
                entry.method
            ));
        }
    }
    let lh_name_len = usize::from(read_u16(data, lh + 26));
    let lh_extra_len = usize::from(read_u16(data, lh + 28));
    let lh_name_end = lh_header_end
        .checked_add(lh_name_len)
        .ok_or_else(|| format!("zip_extract: local header overflow for `{raw_name}`"))?;
    let payload_start = lh_name_end
        .checked_add(lh_extra_len)
        .ok_or_else(|| format!("zip_extract: local header overflow for `{raw_name}`"))?;
    let comp_len = usize::try_from(entry.comp_size)
        .map_err(|_| format!("zip_extract: compressed size out of range for `{raw_name}`"))?;
    let payload_end = payload_start
        .checked_add(comp_len)
        .ok_or_else(|| format!("zip_extract: payload end overflow for `{raw_name}`"))?;
    if payload_end > data.len() {
        return Err(format!(
            "zip_extract: compressed payload for `{raw_name}` extends past end of archive"
        ));
    }
    if strict && payload_end > cd_start {
        return Err(format!(
            "zip_extract: entry `{raw_name}` overlaps central directory"
        ));
    }
    if strict && &data[lh_header_end..lh_name_end] != raw_name.as_bytes() {
        return Err(format!(
            "zip_extract: local header path mismatch for `{raw_name}`"
        ));
    }
    let compressed = &data[payload_start..payload_end];

    let out = match entry.method {
        0 => {
            if entry.comp_size != entry.uncomp_size {
                return Err(format!(
                    "zip_extract: stored entry `{raw_name}` has mismatched sizes ({} vs {})",
                    entry.comp_size, entry.uncomp_size
                ));
            }
            compressed.to_vec()
        }
        8 => {
            let mut decoder =
                DeflateDecoder::new(compressed).take(entry.uncomp_size.saturating_add(1));
            let mut buf =
                Vec::with_capacity(usize::try_from(entry.uncomp_size).unwrap_or(0).min(1 << 20));
            decoder
                .read_to_end(&mut buf)
                .map_err(|e| format!("zip_extract: deflating `{raw_name}` failed: {e}"))?;
            if buf.len() as u64 != entry.uncomp_size {
                return Err(format!(
                    "zip_extract: entry `{raw_name}` decompressed to {} bytes, expected {}",
                    buf.len(),
                    entry.uncomp_size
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
    if crc.sum() != entry.expected_crc {
        return Err(format!(
            "zip_extract: CRC-32 mismatch for `{raw_name}` (got {:#010x}, expected {:#010x})",
            crc.sum(),
            entry.expected_crc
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

fn ensure_parent_dirs(
    rel: &Path,
    entries: &mut BTreeMap<PathBuf, ParsedEntry>,
    strict: bool,
) -> Result<(), String> {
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
        match entries.entry(parent) {
            Entry::Vacant(slot) => {
                slot.insert(ParsedEntry {
                    kind: TreeEntryKind::Dir,
                    size: 0,
                    explicit: false,
                });
            }
            Entry::Occupied(slot) => {
                if strict && !matches!(slot.get().kind, TreeEntryKind::Dir) {
                    return Err(format!(
                        "zip_extract: path `{}` conflicts with non-directory parent `{}`",
                        rel.display(),
                        slot.key().display()
                    ));
                }
            }
        }
    }
    Ok(())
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

    #[test]
    fn inspects_entries_canonically_with_digests_modes_symlinks_and_lengths() {
        let mut zb = ZipBuilder::new();
        zb.add_entry("z_pkg\\mod.py", b"x = 1\n", true, 0o10_0644);
        zb.add_entry("./a_pkg/bin/tool", b"#!/bin/sh\necho hi\n", true, 0o10_0755);
        zb.add_entry("a_pkg/bin/", b"", false, 0o04_0755);
        zb.add_entry("a_pkg/bin/latest", b"tool", false, 0o12_0777);
        zb.add_entry("./a_pkg/README.txt", b"hello\n", false, 0o10_0644);

        let inspected = inspect_zip(&zb.finish()).unwrap();
        let expected = vec![
            (
                TreeEntry {
                    path: PathBuf::from("a_pkg"),
                    kind: TreeEntryKind::Dir,
                },
                0,
            ),
            (
                TreeEntry {
                    path: PathBuf::from("a_pkg/README.txt"),
                    kind: TreeEntryKind::File {
                        digest: Digest::of(b"hello\n"),
                        executable: false,
                    },
                },
                6,
            ),
            (
                TreeEntry {
                    path: PathBuf::from("a_pkg/bin"),
                    kind: TreeEntryKind::Dir,
                },
                0,
            ),
            (
                TreeEntry {
                    path: PathBuf::from("a_pkg/bin/latest"),
                    kind: TreeEntryKind::Symlink("tool".to_owned()),
                },
                4,
            ),
            (
                TreeEntry {
                    path: PathBuf::from("a_pkg/bin/tool"),
                    kind: TreeEntryKind::File {
                        digest: Digest::of(b"#!/bin/sh\necho hi\n"),
                        executable: true,
                    },
                },
                18,
            ),
            (
                TreeEntry {
                    path: PathBuf::from("z_pkg"),
                    kind: TreeEntryKind::Dir,
                },
                0,
            ),
            (
                TreeEntry {
                    path: PathBuf::from("z_pkg/mod.py"),
                    kind: TreeEntryKind::File {
                        digest: Digest::of(b"x = 1\n"),
                        executable: false,
                    },
                },
                6,
            ),
        ];
        assert_eq!(inspected, expected);

        let empty = inspect_zip(&ZipBuilder::new().finish()).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn inspect_rejects_duplicate_and_conflicting_paths() {
        let mut dup_file = ZipBuilder::new();
        dup_file.add_entry("pkg/a.py", b"v1", false, 0o10_0644);
        dup_file.add_entry("./pkg\\a.py", b"v2", false, 0o10_0644);
        let err = inspect_zip(&dup_file.finish()).unwrap_err();
        assert!(err.contains("duplicate entry path"), "{err}");

        let mut dup_dir = ZipBuilder::new();
        dup_dir.add_entry("pkg/", b"", false, 0o04_0755);
        dup_dir.add_entry("./pkg/", b"", false, 0o04_0755);
        let err = inspect_zip(&dup_dir.finish()).unwrap_err();
        assert!(err.contains("duplicate directory entry"), "{err}");

        let mut file_then_child = ZipBuilder::new();
        file_then_child.add_entry("pkg", b"file", false, 0o10_0644);
        file_then_child.add_entry("pkg/a.py", b"child", false, 0o10_0644);
        let err = inspect_zip(&file_then_child.finish()).unwrap_err();
        assert!(err.contains("conflicts with non-directory parent"), "{err}");

        let mut child_then_file = ZipBuilder::new();
        child_then_file.add_entry("pkg/a.py", b"child", false, 0o10_0644);
        child_then_file.add_entry("pkg", b"file", false, 0o10_0644);
        let err = inspect_zip(&child_then_file.finish()).unwrap_err();
        assert!(err.contains("conflicts with existing directory"), "{err}");

        let mut dir_then_file = ZipBuilder::new();
        dir_then_file.add_entry("pkg/", b"", false, 0o04_0755);
        dir_then_file.add_entry("pkg", b"file", false, 0o10_0644);
        let err = inspect_zip(&dir_then_file.finish()).unwrap_err();
        assert!(err.contains("conflicts with existing directory"), "{err}");

        let mut file_then_dir = ZipBuilder::new();
        file_then_dir.add_entry("pkg", b"file", false, 0o10_0644);
        file_then_dir.add_entry("pkg/", b"", false, 0o04_0755);
        let err = inspect_zip(&file_then_dir.finish()).unwrap_err();
        assert!(
            err.contains("conflicts with existing non-directory entry"),
            "{err}"
        );

        let mut symlink_then_child = ZipBuilder::new();
        symlink_then_child.add_entry("link", b"target", false, 0o12_0777);
        symlink_then_child.add_entry("link/a.py", b"child", false, 0o10_0644);
        let err = inspect_zip(&symlink_then_child.finish()).unwrap_err();
        assert!(err.contains("conflicts with non-directory parent"), "{err}");
    }

    #[test]
    fn inspect_rejects_malformed_inputs_without_panicking() {
        assert!(inspect_zip(b"").is_err());
        assert!(inspect_zip(b"not a zip archive at all").is_err());

        // Corrupt payload byte triggers CRC-32 mismatch.
        let mut zb = ZipBuilder::new();
        zb.add_entry("a.txt", b"hello", false, 0o10_0644);
        let mut bad_crc = zb.finish();
        bad_crc[35] ^= 0xff;
        let err = inspect_zip(&bad_crc).unwrap_err();
        assert!(err.contains("CRC-32 mismatch"), "{err}");

        // Declared entry count exceeds central directory capacity.
        let mut zb = ZipBuilder::new();
        zb.add_entry("a.txt", b"hi", false, 0o10_0644);
        let mut bad_count = zb.finish();
        let eocd = bad_count.len() - 22;
        bad_count[eocd + 8..eocd + 10].copy_from_slice(&10u16.to_le_bytes());
        bad_count[eocd + 10..eocd + 12].copy_from_slice(&10u16.to_le_bytes());
        let err = inspect_zip(&bad_count).unwrap_err();
        assert!(err.contains("truncated"), "{err}");

        // Trailing unparsed bytes in central directory.
        let mut zb = ZipBuilder::new();
        zb.add_entry("a.txt", b"hi", false, 0o10_0644);
        zb.add_entry("b.txt", b"yo", false, 0o10_0644);
        let mut trailing_cd = zb.finish();
        let eocd = trailing_cd.len() - 22;
        trailing_cd[eocd + 8..eocd + 10].copy_from_slice(&1u16.to_le_bytes());
        trailing_cd[eocd + 10..eocd + 12].copy_from_slice(&1u16.to_le_bytes());
        let err = inspect_zip(&trailing_cd).unwrap_err();
        assert!(err.contains("trailing"), "{err}");

        // Overflowing ZIP64 EOCD offset must return Err without panicking.
        let mut bad_z64 = Vec::new();
        bad_z64.extend_from_slice(&SIG_ZIP64_LOCATOR.to_le_bytes());
        bad_z64.extend_from_slice(&0u32.to_le_bytes());
        bad_z64.extend_from_slice(&(u64::MAX - 5).to_le_bytes());
        bad_z64.extend_from_slice(&1u32.to_le_bytes());
        bad_z64.extend_from_slice(&SIG_EOCD.to_le_bytes());
        bad_z64.extend_from_slice(&0u16.to_le_bytes());
        bad_z64.extend_from_slice(&0u16.to_le_bytes());
        bad_z64.extend_from_slice(&0xffffu16.to_le_bytes());
        bad_z64.extend_from_slice(&0xffffu16.to_le_bytes());
        bad_z64.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        bad_z64.extend_from_slice(&0xffff_ffffu32.to_le_bytes());
        bad_z64.extend_from_slice(&0u16.to_le_bytes());
        assert!(inspect_zip(&bad_z64).is_err());

        // Local header filename mismatch (central directory vs local header).
        let mut zb = ZipBuilder::new();
        zb.add_entry("good.txt", b"data", false, 0o10_0644);
        let mut mismatch = zb.finish();
        mismatch[30..38].copy_from_slice(b"evil.txt");
        let err = inspect_zip(&mismatch).unwrap_err();
        assert!(err.contains("local header path mismatch"), "{err}");

        // Directory entry carrying non-zero payload.
        let mut dir_payload = ZipBuilder::new();
        dir_payload.add_entry("dir/", b"sneaky", false, 0o04_0755);
        let err = inspect_zip(&dir_payload.finish()).unwrap_err();
        assert!(err.contains("non-zero uncompressed size"), "{err}");

        // Path traversal and absolute paths rejected.
        let mut escape = ZipBuilder::new();
        escape.add_entry("../escape.txt", b"nope", false, 0o10_0644);
        let err = inspect_zip(&escape.finish()).unwrap_err();
        assert!(err.contains("escapes archive root"), "{err}");
    }
}
