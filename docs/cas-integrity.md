# CAS Storage Integrity

`anneal-cas` enforces SHA-256 content integrity **by default** at the storage
layer. Every read, stream open, materialization, and existing-object write or
file import verifies on-disk bytes against the addressed `Digest`, guards
against symlinks and non-regular filesystem entries, and never exposes a
writable CAS inode through a hardlink.

---

## Measured cost and recovery

The [initial paired run](benchmarks/integrity-paired.md) compared a frozen
pre-verification CLI with the first integrated implementation. The
[follow-up](benchmarks/integrity.md) removes a redundant read when recording
artifact sizes and verifies private staged exports. The binaries are identified
by SHA-256 in each report. These development builds ran on a busy Apple silicon
host. Compare strategies within a run, with the reported timing range in mind.

Both runs reproduced silent corruption on all six default-mode baseline
probes. The candidate repaired all 17 faults across the three modes. That
includes three workers racing on one damaged input. The candidate also
matched all 11 independent cold controls. The follow-up measured median
warm overhead of 29 ms for a 72 MiB file workload and 88 ms for a tree of
1,280 files. Concurrent workloads in that follow-up have one round per worker
count, so use the earlier three-round run for repeatability. File-heavy edits
and contention were optimization priorities for the next pass.

The [warm cache comparison](benchmarks/verification-cost.md) measures the
optimized implementation against the previous **hash-verifying** build.
Both use the same SHA-256 addresses, manifest formats, and admission policy.

### Where verification work is shared

- One result lookup checks repeated file and executable digests once. A tree
  manifest at the same address still requires member verification. Overlapping
  remote outputs also transfer once per operation.
- Tree and snapshot checks borrow manifest fields, deduplicate file addresses
  in first-seen order, and hash every distinct file. Checks with at least 64
  members can use up to two helper threads across the process. The caller
  also works, and the first miss or error in input order wins. The same
  budget applies to derived mount checks. Each materialized file in a mount
  is independently mutable and must be checked even when addresses repeat.
- On cold runs that require strict verification, private input staging checks
  the bytes before launch. Internal actions and read-only Linux tree mounts
  retain a separate CAS preflight. Mount validation also checks actual directory
  membership, file types, executable bits, symlink targets, and file content.
- A batch of four or more member addresses pins one open `objects`
  directory, checks its identity at both ends of the operation and opens
  every shard and leaf with symlink refusal. A replaced root cannot yield
  a successful batch. A later request can use a newly created real root.
  [Batch tests](../crates/anneal-cas/src/batch.rs) also cover corruption
  and symlink substitution.
- A later lookup always reads the content again. No successful hash result is
  cached by file size, mtime, inode, or previous access.

## Core guarantees

1. **Verified reads and materialization:** `Cas::get`, `Cas::open_blob`,
   `Cas::verify_blob`, `Cas::link_into`, `Cas::clone_writable_into`, and
   `Cas::clone_private_into` verify SHA-256 before returning bytes or
   publishing a destination file. On mismatch, they fail with a typed
   [`CorruptionError`](#typed-corruption-errors) (`is_corruption(&err) == true`,
   `io::ErrorKind::InvalidData`).
2. **Non-destructive on corruption:** Failed reads, checks, materializations,
   and failed `put_verified_reader` calls **never** silently delete a corrupt
   blob. Corrupt regular blobs remain on disk until replaced atomically with
   verified bytes (or removed explicitly via `Cas::remove_blob` / GC).
3. **Atomic self-healing on writes and imports:** `Cas::put`,
   `Cas::put_verified_reader`, `Cas::put_file_cow`, `Cas::ingest_file`,
   `Cas::ingest_warm_output`, and `Cas::dedup_artifact` inspect and verify any
   existing object at the target digest. If a regular blob is corrupt, it is
   atomically replaced via a private temporary file and `rename(2)` once
   verified bytes are staged. Concurrent readers either observe the old inode
   (which fails SHA-256 verification) or the complete replacement inode.
4. **No hardlinks exposing writable CAS blobs:** `Cas::link_into`,
   `Cas::clone_writable_into`, and `Cas::clone_private_into` never hardlink a
   destination path to a CAS blob inode. They prefer an O(1) copy-on-write
   reflink (`clonefile(2)` on macOS APFS, `ioctl(FICLONE)` on Linux Btrfs/XFS)
   onto a distinct inode and fall back to a single-pass verified streaming copy
   otherwise. `Cas::link_into` sets the private destination mode to `0444`; even
   if a buggy build action runs `chmod +w` and overwrites the destination, the
   CAS blob is untouched.
5. **Symlink, non-regular object, and race guards:**
   - A lookup checks the identity of the `objects` directory before using
     its open descriptor. macOS uses `O_NOFOLLOW_ANY` for the relative path.
     Linux uses `openat2` with `RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH` where
     available and otherwise opens the shard and leaf separately with
     `O_NOFOLLOW`.
   - Existing CAS blobs are opened with `O_NONBLOCK` and checked with
     `fstat` (`file.metadata()?.is_file()`). Symlinks (including dangling
     symlinks and symlinks pointing to valid external files), directories,
     FIFOs, and sockets are rejected immediately with `InvalidData`
     (`is_corruption == false`) without blocking, following, or overwriting.
   - Staging and temporary files are created with `create_new` (`O_CREAT |
     O_EXCL`) and cleaned up by an RAII guard on every error path.
   - Materialization stages into a private sibling file in the destination's
     parent directory, verifies the private staged inode, sets permissions and
     mtime on the open descriptor, and publishes atomically (`hard_link` +
     unlink staging name for `link_into`, preserving `AlreadyExists` without
     following destination symlinks; `rename` for `clone_private_into` /
     `clone_writable_into`, atomically replacing existing files or symlinks
     without touching symlink targets).
6. **Bounded memory and single-pass hashing:**
   - Streaming verification, copy, and ingest reuse a 64 KiB I/O buffer
     per thread (`put_file_streaming` buffers at most 256 KiB before spilling to a
     CAS temp file).
   - `Cas::get` reads directly into the result vector and hashes each newly
     read slice. The initial capacity hint is capped at 1 MiB. The read
     continues to EOF even if the file size changes.
   - Non-CoW fallbacks in materialization and `put_file_cow` copy and hash in a
     single pass instead of copying then re-reading.
   - `Cas::put_verified_reader` verifies an existing blob before reading from
     `reader`, so a valid existing blob avoids consuming the stream.
   - `Cas::ingest_file` and `Cas::ingest_warm_output` keep the digest-cache
     fast path (avoiding re-reading unchanged source files) while verifying the
     referenced CAS blob and self-healing it from the source file if corrupt.

---

## Public API

### Presence checks

| Method | Behavior |
| --- | --- |
| `Cas::has(&self, digest: &Digest) -> bool` | Cheap metadata-only check (`lstat` on `objects`, shard, and blob leaf). Performs no file reads or hashing; returns `false` for symlinks and non-regular entries. |
| `Cas::has_verified(&self, digest: &Digest) -> io::Result<bool>` | Streams the blob in bounded memory and verifies SHA-256. Returns `Ok(true)` if present and valid, `Ok(false)` if missing or if a regular blob fails SHA-256 verification (without deleting it), and `Err(e)` for genuine I/O errors (`PermissionDenied`, `EIO`, etc.) or symlink/non-regular tampering (`InvalidData`, `is_corruption == false`). |

### Verification and typed corruption errors

- `Cas::verify_blob(&self, digest: &Digest) -> io::Result<()>` — preserves its
  existing signature. Returns `Ok(())` on match, `Err(NotFound)` if absent,
  `Err(InvalidData)` wrapping `CorruptionError` (`is_corruption == true`) on
  SHA-256 mismatch, and propagates symlink/non-regular or genuine I/O errors.
- `anneal_cas::is_corruption(err: &io::Error) -> bool` — returns `true` if and
  only if `err` wraps a typed `CorruptionError` (SHA-256 digest mismatch).
- `anneal_cas::corruption_error(err: &io::Error) -> Option<&CorruptionError>` —
  downcasts `err` to inspect `CorruptionError { expected: Digest, actual: Digest }`.

### Error classification matrix

| Condition | `io::ErrorKind` | `is_corruption(&err)` | `has_verified` result |
| --- | --- | :---: | --- |
| Regular blob SHA-256 mismatch | `InvalidData` | `true` | `Ok(false)` |
| `put_verified_reader` stream SHA-256 mismatch | `InvalidData` | `true` | n/a |
| Blob absent | `NotFound` (`get`/`open_blob` return `Ok(None)`) | `false` | `Ok(false)` |
| `put_verified_reader` exceeds `max_bytes` | `InvalidData` | `false` | n/a |
| Symlink, dangling symlink, directory, FIFO, or socket at blob/shard/`objects` path | `InvalidData` | `false` | `Err(InvalidData)` |
| Genuine OS/I/O error (`EACCES`, `EIO`, `ENOSPC`, etc.) | OS kind | `false` | `Err(e)` |

---

## Executor recovery contract

`anneal-cas` deliberately leaves recovery policy to higher layers (such as the
executor and remote-cache fetcher):

- **Hit pre-checks:** Call `cas.has_verified(&digest)?`. Treat `Ok(false)` as a
  cache miss (either absent or corrupt regular blob) and propagate `Err(e)` as
  a real store/I/O failure.
- **Read / materialization errors:** When `get`, `open_blob`, `verify_blob`,
  `link_into`, `clone_writable_into`, or `clone_private_into` returns `Err(e)`:
  - If `anneal_cas::is_corruption(&e)` is `true`, treat the entry as a
    recoverable cache miss (e.g., re-fetch from remote or re-execute the
    action). When the replacement bytes are written via `put`,
    `put_verified_reader`, `put_file_cow`, `ingest_file`, or
    `ingest_warm_output`, the CAS automatically and atomically replaces the
    corrupt regular file.
  - If `anneal_cas::is_corruption(&e)` is `false` (for example `PermissionDenied`,
    `EIO`, or symlink/directory tampering), fail loudly rather than retrying:
    re-executing will not resolve a permissions error or replace a non-regular
    entry.

---

## Limitations and trade-offs

1. **`Cas::open_blob` post-return in-place mutation window:** `open_blob`
   verifies SHA-256 on the opened regular file descriptor and seeks back to
   offset `0` before returning `fs::File`. This prevents TOCTOU against atomic
   renames or symlink swaps, but if an external process with write permission
   mutates that *same inode in place* after `open_blob` returns and before the
   caller finishes reading, the caller can observe mutated bytes. Callers that
   need end-to-end streaming integrity against concurrent in-place mutators
   should hash bytes as they read or prefer `get`, `link_into`, or
   `clone_private_into`.
2. **Metadata-only `Cas::has` and `Cas::blob_size`:** `has` does not read or hash blob contents.
   Output reporting uses `blob_size` after executor verification to avoid hashing an entire artifact just to read its size. CLI `--out` uses `export_into` to verify a private copy before publishing it exclusively.
   Callers must not assume `has(&d) == true` implies `d` is uncorrupted.
3. **No hardlinks from `Cas::link_into`:** Avoiding hardlinks to writable CAS
   blobs means `link_into` returns `LinkKind::Cloned` on CoW filesystems and
   `LinkKind::Copied` on non-CoW filesystems (such as Linux ext4/tmpfs). The
   `LinkKind::Hardlinked` variant is retained for API compatibility, but
   callers that previously relied on `link_into` returning `LinkKind::Hardlinked`
   on Linux now get private copies. Linux compiler and test phases can
   share a single verified, isolated file through a read-only mount.
4. **Verification overhead:** Default integrity verifies SHA-256 on every read,
   materialization, and existing-object put. On CoW filesystems, materialization
   still avoids physical disk duplication (`Cloned`) while paying one linear
   SHA-256 scan over the private clone.
5. **Non-regular entries are not auto-repaired:** If a symlink, directory, FIFO,
   or socket occupies a CAS path (`objects`, `<2-hex>`, or `<62-hex>`), all
   read and write paths refuse to follow or overwrite it and return
   `InvalidData`. Recovery requires cleaning up the tampered path or using a
   clean store.
6. **Concurrent mutations of source files during ingest:** `put_file_cow`,
   `ingest_file`, and `ingest_warm_output` hash their private clone/copy, so
   any committed CAS blob always matches its returned digest. The digest cache
   only records the file identity if `stat` still matches after reading. If a
   caller mutates the source path concurrently during ingest, the CAS captures
   whatever consistent snapshot was read/cloned.
7. **Platform flag coverage:** Atomic `O_NOFOLLOW | O_NONBLOCK` open flags are
   used on macOS and Linux (`x86`, `x86_64`, `aarch64`, `riscv64`, `powerpc64`).
   Other Unix targets fall back to `symlink_metadata` + `fstat` `(dev, ino)`
   identity verification.
8. **Crash vs. power-loss durability:** Blob commits use temp-file + atomic
   `hard_link`/`rename` so process crashes never expose partial blobs, but
   `anneal-cas` does not issue per-blob `fsync(2)` / directory `fsync(2)` calls;
   power-loss durability relies on the underlying filesystem's ordering and
   journaling guarantees.
