//! Comprehensive fault-injection, symlink-guard, self-healing, and concurrent
//! race tests for `anneal-cas` default storage integrity.

use std::fs;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use anneal_core::Digest;

use crate::{corruption_error, is_corruption, Cas, LinkKind};

fn assert_no_temp_debris(dir: &Path) {
    if !dir.exists() {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.starts_with(".tmp") && !name.starts_with(".anneal-cas-stage"),
                "leaked temporary file: {}",
                entry.path().display()
            );
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            }
        }
    }
}

#[test]
fn corrupt_regular_blob_fails_all_reads_and_materializations_without_deleting() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let good = b"verified-payload-for-corruption-check";
    let bad = b"CORRUPTED-PAYLOAD-WRONG-BYTES-HERE!!";
    let digest = cas.put(good).unwrap();
    let blob_path = cas.blob_path(&digest);
    fs::write(&blob_path, bad).unwrap();

    // `has` remains cheap metadata-only.
    assert!(cas.has(&digest));
    // `has_verified` reports false on mismatch without removing the blob.
    assert!(!cas.has_verified(&digest).unwrap());

    // `get` returns typed CorruptionError.
    let err = cas.get(&digest).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(is_corruption(&err));
    let ce = corruption_error(&err).unwrap();
    assert_eq!(ce.expected, digest);
    assert_eq!(ce.actual, Digest::of(bad));

    // `verify_blob` returns typed CorruptionError.
    let err = cas.verify_blob(&digest).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(is_corruption(&err));

    // `open_blob` returns typed CorruptionError.
    let err = cas.open_blob(&digest).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(is_corruption(&err));

    // `link_into` returns typed CorruptionError and leaves no file at dest.
    let link_dest = dir.path().join("out/linked.bin");
    let err = cas.link_into(&digest, &link_dest).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(is_corruption(&err));
    assert!(!link_dest.exists());

    // `clone_writable_into` returns typed CorruptionError and preserves any
    // pre-existing destination file untouched.
    let existing_dest = dir.path().join("out/existing.bin");
    fs::create_dir_all(existing_dest.parent().unwrap()).unwrap();
    fs::write(&existing_dest, b"keep-me-intact").unwrap();
    let err = cas
        .clone_writable_into(&digest, &existing_dest, true)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(is_corruption(&err));
    assert_eq!(fs::read(&existing_dest).unwrap(), b"keep-me-intact");

    // `clone_private_into` to an absent dest leaves nothing behind.
    let priv_dest = dir.path().join("out/private.bin");
    let err = cas
        .clone_private_into(&digest, &priv_dest, false, true)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(is_corruption(&err));
    assert!(!priv_dest.exists());

    // Corrupt blob MUST NOT have been silently removed by any read/check.
    assert!(blob_path.exists());
    assert_eq!(fs::read(&blob_path).unwrap(), bad);
    assert_no_temp_debris(dir.path());
}

#[test]
fn truncated_and_empty_blob_mismatches_are_detected_and_healed() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();

    // Non-empty blob truncated to 0 bytes.
    let data = b"non-empty-content";
    let d_non_empty = cas.put(data).unwrap();
    fs::write(cas.blob_path(&d_non_empty), b"").unwrap();
    assert!(!cas.has_verified(&d_non_empty).unwrap());
    let err = cas.get(&d_non_empty).unwrap_err();
    assert!(is_corruption(&err));
    assert_eq!(corruption_error(&err).unwrap().actual, Digest::of(b""));
    cas.put(data).unwrap();
    assert_eq!(cas.get(&d_non_empty).unwrap().as_deref(), Some(&data[..]));

    // Empty blob corrupted to non-empty bytes.
    let d_empty = cas.put(b"").unwrap();
    fs::write(cas.blob_path(&d_empty), b"junk").unwrap();
    assert!(!cas.has_verified(&d_empty).unwrap());
    let err = cas.verify_blob(&d_empty).unwrap_err();
    assert!(is_corruption(&err));
    cas.put(b"").unwrap();
    assert_eq!(cas.get(&d_empty).unwrap().as_deref(), Some(&b""[..]));
}

#[test]
fn put_atomically_replaces_corrupt_regular_blob_including_readonly() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let good = b"authentic-bytes-for-atomic-heal";
    let bad = b"corrupt-bytes-on-old-inode";
    let digest = cas.put(good).unwrap();
    let blob_path = cas.blob_path(&digest);

    fs::write(&blob_path, bad).unwrap();
    // Even if the corrupt blob itself is read-only (0444), atomic rename
    // replaces it cleanly as long as the shard directory is writable.
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o444)).unwrap();

    // Hold an open fd to the old corrupt inode to verify replacement uses
    // atomic rename (new inode) rather than mutating the old inode in place.
    let mut old_fd = fs::File::open(&blob_path).unwrap();

    assert_eq!(cas.put(good).unwrap(), digest);
    assert!(cas.has_verified(&digest).unwrap());
    assert_eq!(cas.get(&digest).unwrap().as_deref(), Some(&good[..]));

    let mut old_bytes = Vec::new();
    old_fd.read_to_end(&mut old_bytes).unwrap();
    assert_eq!(old_bytes, bad, "atomic rename must not mutate old inode");
    assert_no_temp_debris(dir.path());
}

#[test]
fn put_verified_reader_heals_corrupt_preserves_on_bad_stream_and_skips_valid() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let payload: Vec<u8> = (0..200_000).map(|i| ((i * 31) % 251) as u8).collect();
    let digest = cas.put(&payload).unwrap();
    let blob_path = cas.blob_path(&digest);

    // Existing valid blob: reader must not even be read.
    struct PanicReader;
    impl io::Read for PanicReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            panic!("reader should not be consumed when existing blob is valid");
        }
    }
    cas.put_verified_reader(&digest, PanicReader, payload.len() as u64)
        .unwrap();

    // Corrupt the on-disk blob.
    let bad = b"corrupted-disk-bytes";
    fs::write(&blob_path, bad).unwrap();

    // A bad incoming stream must fail and MUST NOT delete the existing corrupt blob.
    let err = cas
        .put_verified_reader(&digest, io::Cursor::new(b"still-wrong"), 1024 * 1024)
        .unwrap_err();
    assert!(is_corruption(&err));
    assert_eq!(fs::read(&blob_path).unwrap(), bad);

    // An oversized incoming stream must fail (not corruption) and keep existing blob.
    let err = cas
        .put_verified_reader(&digest, io::Cursor::new(&payload), 100)
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(!is_corruption(&err));
    assert_eq!(fs::read(&blob_path).unwrap(), bad);

    // A valid incoming stream atomically heals the corrupt blob.
    cas.put_verified_reader(&digest, io::Cursor::new(&payload), payload.len() as u64)
        .unwrap();
    assert!(cas.has_verified(&digest).unwrap());
    assert_eq!(cas.get(&digest).unwrap().unwrap(), payload);
    assert_no_temp_debris(dir.path());
}

#[test]
fn file_import_paths_verify_and_heal_corrupt_blobs_for_small_and_large_files() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();

    // 1. Small file via ingest_file (warm digest-cache hit must still verify & heal).
    let small = dir.path().join("small.txt");
    let small_bytes = b"small-file-contents";
    fs::write(&small, small_bytes).unwrap();
    let d_small = cas.ingest_file(&small).unwrap();
    assert_eq!(cas.reads(), 1);
    // Warm hit with intact blob does not re-read `small`.
    assert_eq!(cas.ingest_file(&small).unwrap(), d_small);
    assert_eq!(cas.reads(), 1);
    // Corrupt blob -> warm hit detects corruption, re-reads `small`, and heals CAS.
    fs::write(cas.blob_path(&d_small), b"corrupt").unwrap();
    assert_eq!(cas.ingest_file(&small).unwrap(), d_small);
    assert_eq!(cas.reads(), 2);
    assert_eq!(
        cas.get(&d_small).unwrap().as_deref(),
        Some(&small_bytes[..])
    );

    // 2. Large (>256 KiB) file via streaming ingest_file.
    let large = dir.path().join("large.bin");
    let large_bytes: Vec<u8> = (0..400_000).map(|i| ((i * 17) % 253) as u8).collect();
    fs::write(&large, &large_bytes).unwrap();
    let d_large = cas.ingest_file(&large).unwrap();
    fs::write(cas.blob_path(&d_large), b"corrupt-large").unwrap();
    assert_eq!(cas.ingest_file(&large).unwrap(), d_large);
    assert_eq!(cas.get(&d_large).unwrap().unwrap(), large_bytes);

    // 3. Large warm output via ingest_warm_output.
    let warm = dir.path().join("warm.rlib");
    let warm_bytes: Vec<u8> = (0..350_000).map(|i| ((i * 29) % 241) as u8).collect();
    fs::write(&warm, &warm_bytes).unwrap();
    let d_warm = cas.ingest_warm_output(&warm).unwrap();
    fs::write(cas.blob_path(&d_warm), b"corrupt-warm").unwrap();
    assert_eq!(cas.ingest_warm_output(&warm).unwrap(), d_warm);
    assert_eq!(cas.get(&d_warm).unwrap().unwrap(), warm_bytes);

    // 4. Direct put_file_cow heals corrupt existing blob.
    let cow_src = dir.path().join("cow.rlib");
    let cow_bytes: Vec<u8> = (0..300_000).map(|i| ((i * 7) % 239) as u8).collect();
    fs::write(&cow_src, &cow_bytes).unwrap();
    let (d_cow, _) = cas.put_file_cow(&cow_src).unwrap();
    fs::write(cas.blob_path(&d_cow), b"corrupt-cow").unwrap();
    let (d_cow2, _) = cas.put_file_cow(&cow_src).unwrap();
    assert_eq!(d_cow2, d_cow);
    assert_eq!(cas.get(&d_cow).unwrap().unwrap(), cow_bytes);

    assert_no_temp_debris(dir.path());
}

#[cfg(unix)]
#[test]
fn symlink_at_blob_path_is_rejected_never_followed_and_never_overwritten() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let payload = b"legit-bytes-outside-cas";
    let digest = Digest::of(payload);

    // External target file has the EXACT matching bytes — CAS must still reject
    // a symlink at the blob path and must never follow or overwrite it!
    let external = dir.path().join("external-secret.txt");
    fs::write(&external, payload).unwrap();

    let blob_path = cas.blob_path(&digest);
    fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
    symlink(&external, &blob_path).unwrap();

    assert!(!cas.has(&digest));

    let check_non_corruption_invalid = |err: io::Error, op: &str| {
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidData,
            "{op}: expected InvalidData, got {err:?}"
        );
        assert!(
            !is_corruption(&err),
            "{op}: symlink error must not be classified as byte corruption"
        );
    };

    check_non_corruption_invalid(cas.has_verified(&digest).unwrap_err(), "has_verified");
    check_non_corruption_invalid(cas.get(&digest).unwrap_err(), "get");
    check_non_corruption_invalid(cas.verify_blob(&digest).unwrap_err(), "verify_blob");
    check_non_corruption_invalid(cas.open_blob(&digest).unwrap_err(), "open_blob");
    check_non_corruption_invalid(
        cas.link_into(&digest, &dir.path().join("out/a"))
            .unwrap_err(),
        "link_into",
    );
    check_non_corruption_invalid(
        cas.clone_writable_into(&digest, &dir.path().join("out/b"), false)
            .unwrap_err(),
        "clone_writable_into",
    );
    check_non_corruption_invalid(cas.put(payload).unwrap_err(), "put");
    check_non_corruption_invalid(
        cas.put_verified_reader(&digest, io::Cursor::new(payload), 1024)
            .unwrap_err(),
        "put_verified_reader",
    );
    let src_file = dir.path().join("src.bin");
    fs::write(&src_file, payload).unwrap();
    check_non_corruption_invalid(cas.put_file_cow(&src_file).unwrap_err(), "put_file_cow");
    check_non_corruption_invalid(cas.ingest_file(&src_file).unwrap_err(), "ingest_file");
    check_non_corruption_invalid(cas.remove_blob(&digest).unwrap_err(), "remove_blob");

    // Symlink itself and external target must be untouched.
    assert!(fs::symlink_metadata(&blob_path)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read(&external).unwrap(), payload);

    // Dangling symlink must ALSO return InvalidData, never NotFound.
    fs::remove_file(&external).unwrap();
    check_non_corruption_invalid(
        cas.has_verified(&digest).unwrap_err(),
        "dangling has_verified",
    );
    check_non_corruption_invalid(cas.get(&digest).unwrap_err(), "dangling get");
    check_non_corruption_invalid(cas.put(payload).unwrap_err(), "dangling put");
    assert_no_temp_debris(dir.path());
}

#[cfg(unix)]
#[test]
fn directory_and_fifo_at_blob_path_are_rejected_without_blocking() {
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();

    // 1. Directory at blob path.
    let payload_dir = b"blob-is-a-directory";
    let d_dir = Digest::of(payload_dir);
    let p_dir = cas.blob_path(&d_dir);
    fs::create_dir_all(&p_dir).unwrap();
    assert!(!cas.has(&d_dir));
    for err in [
        cas.has_verified(&d_dir).unwrap_err(),
        cas.get(&d_dir).unwrap_err(),
        cas.verify_blob(&d_dir).unwrap_err(),
        cas.open_blob(&d_dir).unwrap_err(),
        cas.link_into(&d_dir, &dir.path().join("out/dir"))
            .unwrap_err(),
        cas.put(payload_dir).unwrap_err(),
    ] {
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!is_corruption(&err));
    }

    // 2. FIFO (named pipe) at blob path must fail immediately without blocking.
    let payload_fifo = b"blob-is-a-fifo";
    let d_fifo = Digest::of(payload_fifo);
    let p_fifo = cas.blob_path(&d_fifo);
    fs::create_dir_all(p_fifo.parent().unwrap()).unwrap();
    let status = Command::new("mkfifo").arg(&p_fifo).status();
    if status.is_ok_and(|s| s.success()) {
        assert!(!cas.has(&d_fifo));
        for err in [
            cas.has_verified(&d_fifo).unwrap_err(),
            cas.get(&d_fifo).unwrap_err(),
            cas.verify_blob(&d_fifo).unwrap_err(),
            cas.open_blob(&d_fifo).unwrap_err(),
            cas.link_into(&d_fifo, &dir.path().join("out/fifo"))
                .unwrap_err(),
            cas.put(payload_fifo).unwrap_err(),
        ] {
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(!is_corruption(&err));
        }
    }
    assert_no_temp_debris(dir.path());
}

#[cfg(unix)]
#[test]
fn symlinked_shard_and_objects_root_are_rejected() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let payload = b"shard-symlink-test";
    let digest = Digest::of(payload);
    let blob_path = cas.blob_path(&digest);
    let shard = blob_path.parent().unwrap();

    // Replace shard directory with a symlink to an external directory.
    let external_dir = dir.path().join("outside");
    fs::create_dir_all(&external_dir).unwrap();
    symlink(&external_dir, shard).unwrap();

    assert!(!cas.has(&digest));
    assert_eq!(
        cas.has_verified(&digest).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        cas.get(&digest).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        cas.put(payload).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(
        cas.link_into(&digest, &dir.path().join("out/x"))
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(
        fs::read_dir(&external_dir).unwrap().next().is_none(),
        "CAS must never write through a symlinked shard"
    );

    // Symlinked `objects` root is rejected by `open_split`.
    let sym_objects = dir.path().join("sym-objects");
    symlink(&external_dir, &sym_objects).unwrap();
    let err = Cas::open_split(&sym_objects, dir.path().join("memo"))
        .err()
        .expect("open_split must reject symlinked objects root");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[cfg(unix)]
#[test]
fn export_verifies_private_bytes_without_clobbering_existing_files() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let digest = cas.put(b"payload").unwrap();
    let dest = dir.path().join("out");
    cas.export_into(&digest, &dest, true).unwrap();
    assert_eq!(dest.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    fs::write(&dest, b"changed").unwrap();
    assert_eq!(
        cas.export_into(&digest, &dest, false).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&dest).unwrap(), b"changed");
    assert!(cas.has_verified(&digest).unwrap());
    fs::remove_file(&dest).unwrap();
    fs::write(cas.blob_path(&digest), b"damaged").unwrap();
    assert_eq!(cas.blob_size(&digest).unwrap(), Some(7));
    assert!(is_corruption(
        &cas.export_into(&digest, &dest, false).unwrap_err()
    ));
    assert!(!dest.exists());
}

#[test]
fn destination_symlinks_and_existing_files_are_handled_safely() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let payload = b"materialized-payload";
    let digest = cas.put(payload).unwrap();

    // 1. `link_into` refuses to overwrite an existing regular file or follow a symlink.
    let existing = dir.path().join("dest/existing.txt");
    fs::create_dir_all(existing.parent().unwrap()).unwrap();
    fs::write(&existing, b"do-not-overwrite").unwrap();
    let err = cas.link_into(&digest, &existing).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&existing).unwrap(), b"do-not-overwrite");

    let victim = dir.path().join("victim.txt");
    fs::write(&victim, b"victim-original").unwrap();
    let sym_dest = dir.path().join("dest/symlink.txt");
    symlink(&victim, &sym_dest).unwrap();
    let err = cas.link_into(&digest, &sym_dest).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&victim).unwrap(), b"victim-original");

    // 2. `clone_writable_into` replaces a symlink at `dest` atomically WITHOUT
    // following it or touching `victim`.
    cas.clone_writable_into(&digest, &sym_dest, false).unwrap();
    assert!(fs::symlink_metadata(&sym_dest).unwrap().is_file());
    assert_eq!(fs::read(&sym_dest).unwrap(), payload);
    assert_eq!(fs::read(&victim).unwrap(), b"victim-original");
    assert_no_temp_debris(dir.path());
}

#[cfg(unix)]
#[test]
fn has_verified_propagates_genuine_io_permission_error() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let digest = cas.put(b"unreadable-blob").unwrap();
    let path = cas.blob_path(&digest);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();

    // Skip assertion only when running as root (where mode 0000 is still readable).
    let probe = fs::File::open(&path);
    if probe.is_err() {
        let err = cas.has_verified(&digest).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!is_corruption(&err));

        let err = cas.get(&digest).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!is_corruption(&err));
    }

    // Restore permissions so tempdir cleanup always succeeds.
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
}

#[cfg(unix)]
#[test]
fn materializing_readonly_blob_preserves_distinct_inodes_and_requested_modes() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let payload = b"readonly-source-blob";
    let digest = cas.put(payload).unwrap();
    let blob_path = cas.blob_path(&digest);
    fs::set_permissions(&blob_path, fs::Permissions::from_mode(0o444)).unwrap();
    let blob_ino = fs::metadata(&blob_path).unwrap().ino();

    let linked = dir.path().join("m/linked");
    let k1 = cas.link_into(&digest, &linked).unwrap();
    assert_ne!(k1, LinkKind::Hardlinked);
    assert_ne!(fs::metadata(&linked).unwrap().ino(), blob_ino);
    assert_eq!(
        fs::metadata(&linked).unwrap().permissions().mode() & 0o777,
        0o444
    );
    assert_eq!(fs::read(&linked).unwrap(), payload);

    let writable = dir.path().join("m/writable");
    let k2 = cas.clone_writable_into(&digest, &writable, true).unwrap();
    assert_ne!(k2, LinkKind::Hardlinked);
    assert_ne!(fs::metadata(&writable).unwrap().ino(), blob_ino);
    assert_eq!(
        fs::metadata(&writable).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert_eq!(fs::read(&writable).unwrap(), payload);

    let ro_exec = dir.path().join("m/ro_exec");
    let k3 = cas
        .clone_private_into(&digest, &ro_exec, false, true)
        .unwrap();
    assert_ne!(k3, LinkKind::Hardlinked);
    assert_ne!(fs::metadata(&ro_exec).unwrap().ino(), blob_ino);
    assert_eq!(
        fs::metadata(&ro_exec).unwrap().permissions().mode() & 0o777,
        0o555
    );
    assert_no_temp_debris(dir.path());
}

#[test]
fn concurrent_healing_and_reading_never_serves_corrupt_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Arc::new(Cas::open(dir.path().join("cas")).unwrap());
    let payload: Arc<Vec<u8>> = Arc::new((0..128 * 1024).map(|i| ((i * 13) % 251) as u8).collect());
    let digest = cas.put(&payload).unwrap();
    let corrupt_payload = vec![0xAAu8; 128 * 1024];
    fs::write(cas.blob_path(&digest), &corrupt_payload).unwrap();

    let src_file = dir.path().join("healer.bin");
    fs::write(&src_file, payload.as_slice()).unwrap();

    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();

    // 4 writers concurrently healing via different put paths.
    for writer_id in 0..4 {
        let cas = Arc::clone(&cas);
        let payload = Arc::clone(&payload);
        let src_file = src_file.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            match writer_id {
                0 => {
                    assert_eq!(cas.put(&payload).unwrap(), digest);
                }
                1 => {
                    cas.put_verified_reader(
                        &digest,
                        io::Cursor::new(payload.as_slice()),
                        1024 * 1024,
                    )
                    .unwrap();
                }
                2 => {
                    let (d, _) = cas.put_file_cow(&src_file).unwrap();
                    assert_eq!(d, digest);
                }
                _ => {
                    assert_eq!(cas.ingest_file(&src_file).unwrap(), digest);
                }
            }
        }));
    }

    // 4 readers / materializers racing against the healers.
    for reader_id in 0..4 {
        let cas = Arc::clone(&cas);
        let payload = Arc::clone(&payload);
        let out_dir = dir.path().join(format!("reader-{reader_id}"));
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for iter in 0..20 {
                match cas.get(&digest) {
                    Ok(Some(bytes)) => assert_eq!(bytes, *payload),
                    Ok(None) => panic!("blob was never removed"),
                    Err(e) => assert!(is_corruption(&e), "unexpected get error: {e:?}"),
                }

                let dest = out_dir.join(format!("item-{iter}.bin"));
                match cas.link_into(&digest, &dest) {
                    Ok(kind) => {
                        assert_ne!(kind, LinkKind::Hardlinked);
                        assert_eq!(fs::read(&dest).unwrap(), *payload);
                    }
                    Err(e) => {
                        assert!(is_corruption(&e), "unexpected link_into error: {e:?}");
                        assert!(
                            !dest.exists(),
                            "corrupt materialization leaked file at dest"
                        );
                    }
                }
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    assert!(cas.has_verified(&digest).unwrap());
    assert_eq!(cas.get(&digest).unwrap().unwrap(), *payload);
    assert_no_temp_debris(dir.path());
}

#[test]
fn adversarial_swap_race_never_materializes_or_returns_corrupt_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Arc::new(Cas::open(dir.path().join("cas")).unwrap());
    let payload: Arc<Vec<u8>> = Arc::new((0..96 * 1024).map(|i| ((i * 23) % 247) as u8).collect());
    let digest = cas.put(&payload).unwrap();
    let blob_path = cas.blob_path(&digest);
    let shard = blob_path.parent().unwrap().to_path_buf();

    let stop = Arc::new(AtomicBool::new(false));
    let valid_reads = Arc::new(AtomicUsize::new(0));
    let corrupt_reads = Arc::new(AtomicUsize::new(0));

    // Tamperer thread atomically swaps valid <-> corrupt regular files in a tight loop.
    let stop_t = Arc::clone(&stop);
    let payload_t = Arc::clone(&payload);
    let blob_path_t = blob_path.clone();
    let tamperer = thread::spawn(move || {
        let bad = vec![0x55u8; 96 * 1024];
        let mut toggle = false;
        let mut seq = 0u64;
        while !stop_t.load(Ordering::Relaxed) {
            let tmp = shard.join(format!("swap-{seq}"));
            seq += 1;
            let data = if toggle {
                payload_t.as_slice()
            } else {
                bad.as_slice()
            };
            fs::write(&tmp, data).unwrap();
            let _ = fs::rename(&tmp, &blob_path_t);
            toggle = !toggle;
        }
        // End on a valid file so post-test checks are deterministic.
        let tmp = shard.join("swap-final");
        fs::write(&tmp, payload_t.as_slice()).unwrap();
        fs::rename(&tmp, &blob_path_t).unwrap();
    });

    let mut readers = Vec::new();
    for worker in 0..4 {
        let cas = Arc::clone(&cas);
        let payload = Arc::clone(&payload);
        let valid_reads = Arc::clone(&valid_reads);
        let corrupt_reads = Arc::clone(&corrupt_reads);
        let out_dir = dir.path().join(format!("swap-worker-{worker}"));
        readers.push(thread::spawn(move || {
            for iter in 0..40 {
                match cas.get(&digest) {
                    Ok(Some(bytes)) => {
                        assert_eq!(bytes, *payload);
                        valid_reads.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if is_corruption(&e) => {
                        corrupt_reads.fetch_add(1, Ordering::Relaxed);
                    }
                    other => panic!("unexpected get outcome during swap race: {other:?}"),
                }

                let dest = out_dir.join(format!("mat-{iter}.bin"));
                match cas.clone_writable_into(&digest, &dest, false) {
                    Ok(kind) => {
                        assert_ne!(kind, LinkKind::Hardlinked);
                        assert_eq!(fs::read(&dest).unwrap(), *payload);
                    }
                    Err(e) if is_corruption(&e) => {
                        assert!(!dest.exists(), "corrupt clone leaked dest");
                    }
                    other => panic!("unexpected clone outcome during swap race: {other:?}"),
                }

                let _ = cas.has_verified(&digest).unwrap();
            }
        }));
    }

    let mut reader_results = Vec::new();
    for r in readers {
        reader_results.push(r.join());
    }
    stop.store(true, Ordering::Relaxed);
    tamperer.join().unwrap();
    for res in reader_results {
        res.unwrap();
    }

    assert!(cas.has_verified(&digest).unwrap());
    assert!(
        valid_reads.load(Ordering::Relaxed) + corrupt_reads.load(Ordering::Relaxed) > 0,
        "readers must have exercised the race"
    );
    assert_no_temp_debris(dir.path());
}

#[test]
fn concurrent_link_into_same_dest_publishes_once_without_corruption() {
    use std::os::unix::fs::MetadataExt;

    let dir = tempfile::tempdir().unwrap();
    let cas = Arc::new(Cas::open(dir.path().join("cas")).unwrap());
    let payload: Arc<Vec<u8>> = Arc::new((0..100_000).map(|i| ((i * 19) % 251) as u8).collect());
    let digest = cas.put(&payload).unwrap();
    let dest = Arc::new(dir.path().join("shared/target.bin"));

    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let winners = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let cas = Arc::clone(&cas);
        let dest = Arc::clone(&dest);
        let barrier = Arc::clone(&barrier);
        let winners = Arc::clone(&winners);
        handles.push(thread::spawn(move || {
            barrier.wait();
            match cas.link_into(&digest, &dest) {
                Ok(kind) => {
                    assert_ne!(kind, LinkKind::Hardlinked);
                    winners.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(winners.load(Ordering::Relaxed), 1);
    assert_eq!(fs::read(dest.as_ref()).unwrap(), *payload);
    assert_eq!(fs::metadata(dest.as_ref()).unwrap().nlink(), 1);
    assert_no_temp_debris(dir.path());
}

#[test]
fn concurrent_cold_puts_of_large_blob_converge_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Arc::new(Cas::open(dir.path().join("cas")).unwrap());
    let payload: Arc<Vec<u8>> = Arc::new((0..320_000).map(|i| ((i * 41) % 251) as u8).collect());
    let expected = Digest::of(&payload);
    let src = dir.path().join("large-src.bin");
    fs::write(&src, payload.as_slice()).unwrap();

    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for idx in 0..threads {
        let cas = Arc::clone(&cas);
        let payload = Arc::clone(&payload);
        let src = src.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            match idx % 3 {
                0 => assert_eq!(cas.put(&payload).unwrap(), expected),
                1 => cas
                    .put_verified_reader(
                        &expected,
                        io::Cursor::new(payload.as_slice()),
                        1024 * 1024,
                    )
                    .unwrap(),
                _ => assert_eq!(cas.put_file_cow(&src).unwrap().0, expected),
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
    assert!(cas.has_verified(&expected).unwrap());
    assert_eq!(cas.get(&expected).unwrap().unwrap(), *payload);
    assert_no_temp_debris(dir.path());
}

#[cfg(unix)]
#[test]
fn objects_root_replaced_removed_and_recreated_after_open() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();
    let payload = b"post-open-objects-root-test";
    let digest = cas.put(payload).unwrap();
    let objects = dir.path().join("cas/objects");

    // 1. Delete `objects` after open -> treated as missing (Ok(None)/false).
    fs::remove_dir_all(&objects).unwrap();
    assert!(!cas.has(&digest));
    assert!(!cas.has_verified(&digest).unwrap());
    assert_eq!(cas.get(&digest).unwrap(), None);
    assert_eq!(cas.blob_size(&digest).unwrap(), None);
    assert_eq!(
        cas.verify_blob(&digest).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(cas.open_blob(&digest).unwrap().is_none());

    // 2. Replace `objects` with a symlink to an external directory containing a
    //    matching blob -> every operation must refuse with InvalidData (not corruption).
    let external = dir.path().join("external-objects");
    let hex = digest.to_hex();
    fs::create_dir_all(external.join(&hex[..2])).unwrap();
    fs::write(external.join(&hex[..2]).join(&hex[2..]), payload).unwrap();
    symlink(&external, &objects).unwrap();

    assert!(!cas.has(&digest));
    for err in [
        cas.has_verified(&digest).unwrap_err(),
        cas.get(&digest).unwrap_err(),
        cas.verify_blob(&digest).unwrap_err(),
        cas.open_blob(&digest).unwrap_err(),
        cas.blob_size(&digest).unwrap_err(),
        cas.link_into(&digest, &dir.path().join("out/sym-root"))
            .unwrap_err(),
        cas.put(payload).unwrap_err(),
    ] {
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!is_corruption(&err));
    }

    // 3. Remove the symlink and recreate `objects` at a fresh inode via `put` ->
    //    `Cas` transparently handles the new directory inode.
    fs::remove_file(&objects).unwrap();
    let payload2 = b"recreated-objects-root-payload";
    let digest2 = cas.put(payload2).unwrap();
    assert!(cas.has(&digest2));
    assert!(cas.has_verified(&digest2).unwrap());
    assert_eq!(
        cas.blob_size(&digest2).unwrap(),
        Some(payload2.len() as u64)
    );
    assert_eq!(cas.get(&digest2).unwrap().as_deref(), Some(&payload2[..]));
    cas.verify_blob(&digest2).unwrap();
    let dest = dir.path().join("out/recreated");
    cas.link_into(&digest2, &dest).unwrap();
    assert_eq!(fs::read(&dest).unwrap(), payload2);
    assert_no_temp_debris(dir.path());
}

#[cfg(unix)]
#[test]
fn dangling_shard_file_shard_fifo_shard_and_socket_blob_are_rejected() {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;
    use std::process::Command;

    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();

    let assert_structural_invalid = |digest: &Digest, payload: &[u8], label: &str| {
        assert!(!cas.has(digest), "{label}: has must be false");
        for (op, err) in [
            ("has_verified", cas.has_verified(digest).unwrap_err()),
            ("get", cas.get(digest).unwrap_err()),
            ("verify_blob", cas.verify_blob(digest).unwrap_err()),
            ("open_blob", cas.open_blob(digest).unwrap_err()),
            ("blob_size", cas.blob_size(digest).unwrap_err()),
            (
                "link_into",
                cas.link_into(digest, &dir.path().join(format!("out/{label}")))
                    .unwrap_err(),
            ),
            ("put", cas.put(payload).unwrap_err()),
        ] {
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidData,
                "{label}/{op}: expected InvalidData, got {err:?}"
            );
            assert!(
                !is_corruption(&err),
                "{label}/{op}: structural error must not be classified as corruption"
            );
        }
    };

    // 1. Dangling symlink at shard directory must return InvalidData, never NotFound.
    let p_dangling = b"dangling-shard-payload";
    let d_dangling = Digest::of(p_dangling);
    let shard_dangling = cas.blob_path(&d_dangling).parent().unwrap().to_path_buf();
    symlink(dir.path().join("does-not-exist"), &shard_dangling).unwrap();
    assert_structural_invalid(&d_dangling, p_dangling, "dangling_shard");
    fs::remove_file(&shard_dangling).unwrap();

    // 2. Regular file at shard directory.
    let p_file_shard = b"file-shard-payload";
    let d_file_shard = Digest::of(p_file_shard);
    let shard_file = cas.blob_path(&d_file_shard).parent().unwrap().to_path_buf();
    fs::write(&shard_file, b"not-a-dir").unwrap();
    assert_structural_invalid(&d_file_shard, p_file_shard, "file_shard");
    fs::remove_file(&shard_file).unwrap();

    // 3. FIFO at shard directory (must fail immediately without blocking).
    let p_fifo_shard = b"fifo-shard-payload";
    let d_fifo_shard = Digest::of(p_fifo_shard);
    let shard_fifo = cas.blob_path(&d_fifo_shard).parent().unwrap().to_path_buf();
    if Command::new("mkfifo")
        .arg(&shard_fifo)
        .status()
        .is_ok_and(|s| s.success())
    {
        assert_structural_invalid(&d_fifo_shard, p_fifo_shard, "fifo_shard");
        fs::remove_file(&shard_fifo).unwrap();
    }

    // 4. Unix domain socket at blob leaf (use a short `/tmp` subdir if tempdir
    //    path would exceed sun_path's 104-byte limit on macOS).
    let sock_dir = tempfile::Builder::new().prefix("acas").tempdir_in("/tmp");
    if let Ok(sock_dir) = sock_dir {
        let sock_cas = Cas::open(sock_dir.path()).unwrap();
        let p_sock = b"socket-blob-payload";
        let d_sock = Digest::of(p_sock);
        let blob_sock = sock_cas.blob_path(&d_sock);
        fs::create_dir_all(blob_sock.parent().unwrap()).unwrap();
        if let Ok(_listener) = UnixListener::bind(&blob_sock) {
            assert!(!sock_cas.has(&d_sock));
            for err in [
                sock_cas.has_verified(&d_sock).unwrap_err(),
                sock_cas.get(&d_sock).unwrap_err(),
                sock_cas.verify_blob(&d_sock).unwrap_err(),
                sock_cas.open_blob(&d_sock).unwrap_err(),
                sock_cas.blob_size(&d_sock).unwrap_err(),
                sock_cas
                    .link_into(&d_sock, &sock_dir.path().join("out"))
                    .unwrap_err(),
                sock_cas.put(p_sock).unwrap_err(),
            ] {
                assert_eq!(err.kind(), io::ErrorKind::InvalidData);
                assert!(!is_corruption(&err));
            }
        }
    }
    assert_no_temp_debris(dir.path());
}

#[test]
fn streaming_and_direct_get_boundary_sizes_verify_and_detect_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let cas = Cas::open(dir.path().join("cas")).unwrap();

    // Exercise exact boundaries around 0, probe (64 B), STREAM_BUF_BYTES (64 KiB),
    // and GET_CAPACITY_HINT_CAP (1 MiB).
    let sizes = [
        0usize, 1, 63, 64, 65, 65_535, 65_536, 65_537, 131_072, 1_048_575, 1_048_576, 1_048_577,
    ];

    for (idx, &len) in sizes.iter().enumerate() {
        let payload: Vec<u8> = (0..len)
            .map(|i| ((i.wrapping_mul(37).wrapping_add(idx * 13)) & 0xff) as u8)
            .collect();
        let digest = cas.put(&payload).unwrap();
        assert_eq!(digest, Digest::of(&payload), "len={len}");
        assert!(cas.has(&digest), "len={len}");
        assert!(cas.has_verified(&digest).unwrap(), "len={len}");
        assert_eq!(cas.blob_size(&digest).unwrap(), Some(len as u64));
        assert_eq!(cas.get(&digest).unwrap().as_deref(), Some(&payload[..]));
        cas.verify_blob(&digest).unwrap();

        let mut streamed = Vec::new();
        cas.open_blob(&digest)
            .unwrap()
            .unwrap()
            .read_to_end(&mut streamed)
            .unwrap();
        assert_eq!(streamed, payload, "open_blob len={len}");

        let dest = dir.path().join(format!("mat/{len}.bin"));
        cas.link_into(&digest, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), payload, "link_into len={len}");
    }

    // Flip the final byte of key boundary blobs and confirm corruption is caught.
    for &len in &[1usize, 65_536, 65_537, 1_048_577] {
        let payload = vec![0x3Cu8; len];
        let digest = cas.put(&payload).unwrap();
        let mut corrupt = payload.clone();
        corrupt[len - 1] ^= 0x01;
        fs::write(cas.blob_path(&digest), &corrupt).unwrap();

        assert!(!cas.has_verified(&digest).unwrap(), "corrupt len={len}");
        assert!(is_corruption(&cas.get(&digest).unwrap_err()));
        assert!(is_corruption(&cas.verify_blob(&digest).unwrap_err()));
        assert!(is_corruption(&cas.open_blob(&digest).unwrap_err()));
    }
    assert_no_temp_debris(dir.path());
}

#[test]
fn short_reading_stream_hashes_identically_across_chunk_boundary() {
    struct ShortReader<'a> {
        data: &'a [u8],
        step: usize,
    }
    impl io::Read for ShortReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.data.len().min(buf.len()).min(self.step);
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    for len in [0usize, 100, 65_535, 65_536, 65_537, 80_000] {
        let data: Vec<u8> = (0..len).map(|i| ((i * 19 + 7) & 0xff) as u8).collect();
        let expected = Digest::of(&data);
        let mut reader = ShortReader {
            data: &data,
            step: 17,
        };
        let actual = crate::hash_reader_streaming(&mut reader).unwrap();
        assert_eq!(
            actual, expected,
            "short reader digest mismatch for len={len}"
        );
    }
}
