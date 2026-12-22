//! Cheap, analysis-time fingerprints for the parts of a toolchain that a
//! tool path alone does not identify.
//!
//! * [`local_tree`]: a local `root` is mutable. Replacing only a shared
//!   library or a standard-library rlib (same file names) must change the
//!   identity, so the library directories of each local prefix are listed and
//!   stat'ed. Nothing is hashed and no toolchain program runs.
//! * [`rust_linker`]: the `rust-linker` host ABI links with the platform
//!   linker and, on macOS, the active SDK. Those come from the host, not from
//!   the pinned archive, so they enter the identity as portable values: the
//!   SDK's canonical name and build, and Mach-O UUIDs of `ld` and `clang`
//!   (macOS), or content digests of `cc` and `ld` (Linux).

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use anneal_core::DigestHasher;

/// Library directories of `prefix` (depth one each) whose contents a compiler
/// loads at run time: `lib/`, `libexec/`, and for a Rust sysroot every
/// `lib/rustlib/<target>/{lib,bin,bin/gcc-ld}`.
fn library_dirs(prefix: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![prefix.join("lib"), prefix.join("libexec")];
    if let Ok(targets) = fs::read_dir(prefix.join("lib/rustlib")) {
        let mut targets: Vec<PathBuf> = targets
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        targets.sort();
        for target in targets {
            dirs.push(target.join("lib"));
            dirs.push(target.join("bin"));
            dirs.push(target.join("bin/gcc-ld"));
        }
    }
    dirs
}

#[cfg(unix)]
fn stat_key(meta: &fs::Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    format!(
        "{}:{}:{}:{}.{}:{}.{}:{:o}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.mode()
    )
}

#[cfg(not(unix))]
fn stat_key(meta: &fs::Metadata) -> String {
    format!("{}:{:?}", meta.len(), meta.modified().ok())
}

/// Fingerprint the library directories of each local `prefix`.
///
/// Every entry's name, type and inode metadata (device, inode, size, mtime,
/// ctime, mode) is hashed; symlinks also record their target and the
/// metadata of what they point to. An in-place overwrite changes mtime and
/// ctime, a rename-over changes the inode, and an added or removed file
/// changes the listing, so all three invalidate the identity without
/// reading file contents.
pub(crate) fn local_tree(prefixes: &[PathBuf]) -> String {
    let mut hash = DigestHasher::new();
    hash.update(b"anneal-local-tree-v1\0");
    let mut entries = 0usize;
    // Every library contributes, even for large multi-target sysroots.
    for prefix in prefixes {
        hash.update(prefix.as_os_str().as_encoded_bytes());
        hash.update(b"\0");
        for dir in library_dirs(prefix) {
            let Ok(listing) = fs::read_dir(&dir) else {
                continue;
            };
            let mut names: Vec<_> = listing
                .filter_map(Result::ok)
                .map(|e| e.file_name())
                .collect();
            names.sort();
            hash.update(dir.as_os_str().as_encoded_bytes());
            hash.update(b"\0");
            for name in names {
                entries += 1;
                let path = dir.join(&name);
                hash.update(name.as_encoded_bytes());
                hash.update(b"\0");
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        hash.update(b"l:");
                        if let Ok(target) = fs::read_link(&path) {
                            hash.update(target.as_os_str().as_encoded_bytes());
                        }
                        hash.update(b"\0");
                        if let Ok(meta) = fs::metadata(&path) {
                            hash.update(stat_key(&meta).as_bytes());
                        }
                    }
                    Ok(meta) => hash.update(stat_key(&meta).as_bytes()),
                    Err(_) => hash.update(b"?"),
                }
                hash.update(b"\n");
            }
        }
    }
    let digest = hash.finalize().to_hex();
    format!("tree={entries}:{}", &digest[..32])
}

/// Identity parts for the `rust-linker` host ABI. `developer_dir` and `sdkroot`
/// are the values the sandboxed `cc` will see.
pub(crate) fn rust_linker(developer_dir: Option<&Path>, sdkroot: Option<&Path>) -> Vec<String> {
    if cfg!(target_os = "macos") {
        macos_linker(developer_dir, sdkroot)
    } else {
        let _ = (developer_dir, sdkroot);
        ["cc", "ld"]
            .into_iter()
            .map(|tool| {
                let path = Path::new("/usr/bin").join(tool);
                format!(
                    "abi_{tool}={}",
                    file_digest(&path).unwrap_or_else(|| "missing".into())
                )
            })
            .collect()
    }
}

fn macos_linker(developer_dir: Option<&Path>, sdkroot: Option<&Path>) -> Vec<String> {
    let Some(dev) = developer_dir else {
        return vec!["abi_developer_dir=missing".into()];
    };
    // Command Line Tools keep the toolchain in `usr/bin`; Xcode in its
    // default toolchain. `/usr/bin/cc` dispatches to one of these.
    let bin = [
        dev.join("Toolchains/XcodeDefault.xctoolchain/usr/bin"),
        dev.join("usr/bin"),
    ]
    .into_iter()
    .find(|bin| bin.join("ld").is_file());
    let sdk = sdkroot.map(Path::to_path_buf).or_else(|| {
        [
            dev.join("Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"),
            dev.join("SDKs/MacOSX.sdk"),
        ]
        .into_iter()
        .find(|sdk| sdk.is_dir())
    });
    let mut parts = vec![format!(
        "abi_sdk={}",
        sdk.as_deref()
            .and_then(sdk_identity)
            .unwrap_or_else(|| "missing".into())
    )];
    for tool in ["ld", "clang"] {
        let value = bin
            .as_ref()
            .map(|bin| bin.join(tool))
            .and_then(|path| {
                macho_uuid(&path)
                    .map(|uuid| format!("uuid:{uuid}"))
                    .or_else(|| file_digest(&path))
            })
            .unwrap_or_else(|| "missing".into());
        parts.push(format!("abi_{tool}={value}"));
    }
    parts
}

/// `<CanonicalName>@<ProductBuildVersion>`, e.g. `macosx26.5@25F70`, from the
/// SDK's own metadata files. Never runs `xcrun`.
fn sdk_identity(sdk: &Path) -> Option<String> {
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(sdk.join("SDKSettings.json")).ok()?).ok()?;
    let name = settings
        .get("CanonicalName")
        .or_else(|| settings.get("Version"))?
        .as_str()?
        .to_owned();
    let build = fs::read_to_string(sdk.join("System/Library/CoreServices/SystemVersion.plist"))
        .ok()
        .and_then(|plist| plist_string(&plist, "ProductBuildVersion"))
        .unwrap_or_else(|| "unknown".into());
    Some(format!("{name}@{build}"))
}

fn plist_string(plist: &str, key: &str) -> Option<String> {
    let after = plist.split(&format!("<key>{key}</key>")).nth(1)?;
    let value = after.trim_start().strip_prefix("<string>")?;
    Some(value.split("</string>").next()?.trim().to_owned())
}

/// SHA-256 of a file, memoized by its inode metadata so repeated resolutions
/// in one process (or a long-running server) do not re-read it.
fn file_digest(path: &Path) -> Option<String> {
    type Memo = Mutex<HashMap<(PathBuf, String), String>>;
    static MEMO: OnceLock<Memo> = OnceLock::new();
    let canonical = fs::canonicalize(path).ok()?;
    let meta = fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    let key = (canonical, stat_key(&meta));
    let memo = MEMO.get_or_init(Default::default);
    if let Some(hit) = memo.lock().ok()?.get(&key) {
        return Some(hit.clone());
    }
    let mut file = fs::File::open(&key.0).ok()?;
    let mut hash = DigestHasher::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    let digest = format!("sha256:{}", hash.finalize().to_hex());
    memo.lock().ok()?.insert(key, digest.clone());
    Some(digest)
}

/// The `LC_UUID` of a Mach-O file (thin or universal, host slice), which
/// identifies a build of Apple's `ld` or `clang` without hashing hundreds of
/// megabytes.
pub(crate) fn macho_uuid(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 32];
    file.read_exact(&mut header).ok()?;
    let be = |b: &[u8]| u32::from_be_bytes(b[..4].try_into().unwrap());
    let le = |b: &[u8]| u32::from_le_bytes(b[..4].try_into().unwrap());
    let mut offset = 0u64;
    if matches!(be(&header), 0xcafe_babe | 0xcafe_babf) {
        let fat64 = be(&header) == 0xcafe_babf;
        let count = be(&header[4..]).min(64) as usize;
        let width = if fat64 { 32 } else { 20 };
        let mut table = vec![0u8; count * width];
        file.seek(SeekFrom::Start(8)).ok()?;
        file.read_exact(&mut table).ok()?;
        let host: u32 = if cfg!(target_arch = "aarch64") {
            0x0100_000c
        } else {
            0x0100_0007
        };
        offset = table.chunks(width).find_map(|arch| {
            (be(arch) == host).then(|| {
                if fat64 {
                    u64::from_be_bytes(arch[8..16].try_into().unwrap())
                } else {
                    u64::from(be(&arch[8..]))
                }
            })
        })?;
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut header).ok()?;
    }
    if le(&header) != 0xfeed_facf {
        return None;
    }
    let commands = le(&header[16..]) as usize;
    let size = (le(&header[20..]) as usize).min(1 << 20);
    let mut table = vec![0u8; size];
    file.seek(SeekFrom::Start(offset + 32)).ok()?;
    file.read_exact(&mut table).ok()?;
    let mut at = 0usize;
    for _ in 0..commands {
        let command = table.get(at..at + 8)?;
        let (kind, len) = (le(command), le(&command[4..]) as usize);
        if kind == 0x1b {
            let uuid = table.get(at + 8..at + 24)?;
            return Some(uuid.iter().map(|b| format!("{b:02x}")).collect());
        }
        if len < 8 {
            return None;
        }
        at += len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fingerprint(root: &Path) -> String {
        local_tree(&[root.to_owned()])
    }

    #[test]
    fn library_only_replacement_changes_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let std = root.join("lib/rustlib/host-triple/lib");
        fs::create_dir_all(&std).unwrap();
        fs::write(root.join("lib/librustc_driver-0123.so"), b"driver").unwrap();
        fs::write(std.join("libstd-0123.rlib"), b"std").unwrap();
        let first = fingerprint(root);
        assert_eq!(first, fingerprint(root), "stable without changes");
        // lib/librustc_driver, lib/rustlib and the rlib.
        assert!(first.starts_with("tree=3:"), "{first}");

        // Rename-over with the same name (what rustup and package managers do).
        let staged = root.join("staged");
        fs::write(&staged, b"std").unwrap();
        fs::rename(&staged, std.join("libstd-0123.rlib")).unwrap();
        let renamed = fingerprint(root);
        assert_ne!(first, renamed);

        // In-place overwrite of the driver library, same length.
        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(root.join("lib/librustc_driver-0123.so"), b"DRIVER").unwrap();
        let rewritten = fingerprint(root);
        assert_ne!(renamed, rewritten);

        // An added library.
        fs::write(std.join("libextra-0123.rlib"), b"x").unwrap();
        assert_ne!(rewritten, fingerprint(root));
    }

    #[test]
    fn unrelated_files_do_not_change_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("lib")).unwrap();
        fs::create_dir_all(root.join("share/doc")).unwrap();
        fs::write(root.join("lib/libfoo.so"), b"foo").unwrap();
        let first = fingerprint(root);
        fs::write(root.join("share/doc/README"), b"docs").unwrap();
        assert_eq!(first, fingerprint(root));
    }

    #[test]
    fn plist_values_parse() {
        let plist = "<dict>\n\t<key>ProductBuildVersion</key>\n\t<string>25F70</string>\n</dict>";
        assert_eq!(
            plist_string(plist, "ProductBuildVersion").as_deref(),
            Some("25F70")
        );
        assert_eq!(plist_string(plist, "Missing"), None);
    }

    #[test]
    fn sdk_identity_reads_metadata_files() {
        let dir = tempfile::tempdir().unwrap();
        let sdk = dir.path();
        fs::write(
            sdk.join("SDKSettings.json"),
            r#"{"CanonicalName":"macosx26.5","Version":"26.5"}"#,
        )
        .unwrap();
        assert_eq!(sdk_identity(sdk).as_deref(), Some("macosx26.5@unknown"));
        let core = sdk.join("System/Library/CoreServices");
        fs::create_dir_all(&core).unwrap();
        fs::write(
            core.join("SystemVersion.plist"),
            "<key>ProductBuildVersion</key><string>25F70</string>",
        )
        .unwrap();
        assert_eq!(sdk_identity(sdk).as_deref(), Some("macosx26.5@25F70"));
    }

    #[test]
    fn developer_tools_update_changes_the_linker_identity() {
        // A Command Line Tools layout: an update retargets `SDKs/MacOSX.sdk`
        // and replaces `usr/bin/ld` at the same paths.
        let dir = tempfile::tempdir().unwrap();
        let dev = dir.path();
        let bin = dev.join("usr/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("ld"), b"ld one").unwrap();
        fs::write(bin.join("clang"), b"clang one").unwrap();
        for (sdk, name) in [
            ("MacOSX15.5.sdk", "macosx15.5"),
            ("MacOSX26.5.sdk", "macosx26.5"),
        ] {
            let root = dev.join("SDKs").join(sdk);
            fs::create_dir_all(&root).unwrap();
            fs::write(
                root.join("SDKSettings.json"),
                format!(r#"{{"CanonicalName":"{name}"}}"#),
            )
            .unwrap();
        }
        let link = dev.join("SDKs/MacOSX.sdk");
        std::os::unix::fs::symlink("MacOSX15.5.sdk", &link).unwrap();
        let first = macos_linker(Some(dev), None);
        assert_eq!(first[0], "abi_sdk=macosx15.5@unknown");
        assert!(first[1].starts_with("abi_ld=sha256:"), "{first:?}");
        assert_eq!(first, macos_linker(Some(dev), None));

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("MacOSX26.5.sdk", &link).unwrap();
        let sdk_updated = macos_linker(Some(dev), None);
        assert_eq!(sdk_updated[0], "abi_sdk=macosx26.5@unknown");
        assert_eq!(sdk_updated[1..], first[1..]);

        fs::write(bin.join("ld"), b"ld two").unwrap();
        let linker_updated = macos_linker(Some(dev), None);
        assert_ne!(linker_updated[1], sdk_updated[1]);
        // An explicit SDKROOT wins over the developer directory's default.
        let pinned = macos_linker(Some(dev), Some(&dev.join("SDKs/MacOSX15.5.sdk")));
        assert_eq!(pinned[0], "abi_sdk=macosx15.5@unknown");
    }

    #[test]
    fn macho_uuid_ignores_non_macho_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain");
        fs::write(&file, [0u8; 64]).unwrap();
        assert_eq!(macho_uuid(&file), None);
    }

    #[test]
    fn macho_uuid_reads_the_host_slice_of_a_universal_binary() {
        // Sealed tests cannot assume a system executable is readable.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("universal");
        let mut file = vec![0u8; 160];
        file[0..4].copy_from_slice(&0xcafe_babe_u32.to_be_bytes());
        file[4..8].copy_from_slice(&2u32.to_be_bytes());
        for (index, cpu) in [0x0100_0007_u32, 0x0100_000c].into_iter().enumerate() {
            let arch = 8 + 20 * index;
            let offset = 48 + 56 * index;
            file[arch..arch + 4].copy_from_slice(&cpu.to_be_bytes());
            file[arch + 8..arch + 12].copy_from_slice(&(offset as u32).to_be_bytes());
            file[arch + 12..arch + 16].copy_from_slice(&56u32.to_be_bytes());
            let slice = &mut file[offset..offset + 56];
            slice[0..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
            slice[4..8].copy_from_slice(&cpu.to_le_bytes());
            slice[16..20].copy_from_slice(&1u32.to_le_bytes());
            slice[20..24].copy_from_slice(&24u32.to_le_bytes());
            slice[32..36].copy_from_slice(&0x1b_u32.to_le_bytes());
            slice[36..40].copy_from_slice(&24u32.to_le_bytes());
            slice[40..56].fill(index as u8 + 1);
        }
        fs::write(&path, file).unwrap();
        let byte = if cfg!(target_arch = "aarch64") {
            "02"
        } else {
            "01"
        };
        assert_eq!(macho_uuid(&path), Some(byte.repeat(16)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_linker_identity_names_sdk_and_linker_builds() {
        let dev = std::env::var_os("DEVELOPER_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/Library/Developer/CommandLineTools"));
        if !dev.join("usr/bin/ld").is_file()
            && !dev
                .join("Toolchains/XcodeDefault.xctoolchain/usr/bin/ld")
                .is_file()
        {
            return;
        }
        let parts = rust_linker(Some(&dev), None);
        assert!(parts[0].starts_with("abi_sdk=macosx"), "{parts:?}");
        assert!(parts[1].starts_with("abi_ld=uuid:"), "{parts:?}");
        assert!(parts[2].starts_with("abi_clang=uuid:"), "{parts:?}");
        assert_eq!(parts, rust_linker(Some(&dev), None));
        let missing = rust_linker(Some(Path::new("/nonexistent")), None);
        assert_eq!(
            missing,
            ["abi_sdk=missing", "abi_ld=missing", "abi_clang=missing"]
        );
    }
}
