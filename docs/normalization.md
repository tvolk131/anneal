# Safe Low-Cost Normalization

Anneal's normalization layer (`--execution-policy normalized`, also layered beneath `--execution-policy hermit`) removes common ambient sources of build and packaging nondeterminism at near-zero runtime overhead, without weakening security or overclaiming OS-level determinism.

It has two parts:

1. **Cooperative environment normalization** (`anneal_exec::normalize`): a small, versioned set of deterministic environment defaults merged beneath each action's declared environment.
2. **Deterministic packaging rules** (`tar_pkg` and `oci_image` in `anneal-rules`): canonical input ordering, conflict detection, normalized modes/ownership/timestamps, and metadata-stripped archive emission.

---

## Cooperative Environment Normalization

When an action executes under `--execution-policy normalized` (or `--execution-policy hermit`), the executor merges the action's declared environment (`action.env()`) on top of `anneal_exec::normalize::DEFAULTS` via `anneal_exec::normalize::environment(&declared)`.

### Default variables (`anneal-normalize-v1`)

| Variable | Default value | Purpose |
|---|---|---|
| `SOURCE_DATE_EPOCH` | `946684800` (`2000-01-01T00:00:00Z`) | Standard reproducible-builds timestamp for compilers, archivers, doc generators, and packaging tools that honor `SOURCE_DATE_EPOCH`. Chosen over Unix epoch `0` because ZIP/DOS timestamps require dates on or after `1980-01-01` (`315532800`) and some tools treat `0` as unset. |
| `TZ` | `UTC` | Eliminates host timezone variance in formatted timestamps and date libraries. |
| `LANG` | `C.UTF-8` | Deterministic POSIX/UTF-8 locale matching [sandbox-contract.md](sandbox-contract.md). |
| `LC_ALL` | `C.UTF-8` | Fixes collation (`LC_COLLATE`), numeric formatting, and character classification to deterministic `C.UTF-8` without breaking tools that require UTF-8 encoding. |
| `ZERO_AR_DATE` | `1` | Instructs Darwin/Apple `ar`/`libtool` and LLVM `llvm-ar` to zero timestamps in static `.a` archives; harmlessly ignored by other tools. |

### Override and cache-keying rules

- **Explicit declarations always win**: Any variable declared in `action.env()` (including an explicit empty string) overwrites the corresponding default and is preserved verbatim. For example, `python_workspace` explicitly declares `SOURCE_DATE_EPOCH=315532800` for wheel/PEP 517 steps, and normalization preserves `315532800`.
- **POSIX `LC_ALL` precedence**: Because `LC_ALL` overrides `LANG` and individual `LC_*` categories in POSIX, an action that intentionally needs a non-default locale must override `LC_ALL` explicitly.
- **Versioned cache key separation**: `anneal_exec::normalize::VERSION` (`"anneal-normalize-v1"`) is folded into cache keying whenever normalization is active. Any change to `DEFAULTS` must bump `VERSION` so normalized cache entries never alias across different default environments.

---

## What Normalization Deliberately Does NOT Do

Normalization is intentionally **safe** and **cooperative**. It does not silently alter security properties, inject noisy tool flags, or pretend to virtualize kernel interfaces:

- **No unsafe global predictable randomness**: Normalization does **not** set `PYTHONHASHSEED=0`, `PERL_HASH_SEED=0`, `PERL_PERTURB_KEYS=0`, or inject `LD_PRELOAD` RNG hooks globally. Disabling hash randomization globally weakens HashDoS defenses and can silently break code or tests that expect randomized hashing. Individual rules that require a fixed hash seed for an isolated build step declare it explicitly in their own keyed action environment.
- **No deprecated stderr-noisy variables**: Normalization does **not** set `GZIP=-n`, because GNU `gzip` prints a deprecation warning to `stderr` whenever `GZIP` is present in the environment. Archive producers pass `-n` explicitly instead.
- **Not clock virtualization**: `SOURCE_DATE_EPOCH` and `TZ=UTC` only affect tools that cooperatively read them. Direct clock syscalls (`clock_gettime`, `gettimeofday`, `time`, `SystemTime::now`) still read the real host clock unless the action runs under a deterministic execution backend such as `--execution-policy hermit`.
- **Not filesystem metadata or scheduler virtualization**: Normalization does **not** virtualize file `stat` mtimes, inode numbers, `readdir` directory-entry order, PIDs, ASLR, or thread scheduling. Tools that embed file mtimes or iterate directories in raw `readdir` order must normalize internally (as `tar_pkg` and `oci_image` do) or run under stronger isolation.
- **Not a proof of determinism**: Like sandboxing ([sandbox-contract.md](sandbox-contract.md)), normalization eliminates common ambient variance at low cost; it does not prove that an arbitrary action is reproducible.

---

## Deterministic Packaging Rules

Packaging rules produce deterministic archives unconditionally, independent of `--execution-policy`:

### `tar_pkg`

- **Analysis-time input canonicalization**: Direct `srcs` and routed `deps` are normalized to clean relative paths, sorted deterministically, and exact duplicates are deduplicated so declaration order and duplicate entries never affect action scripts or cache digests. Conflicting entries mapped to the same path (different source or artifact kind) and file-as-directory collisions are rejected with a rule error.
- **Staging hygiene**: The packaging action runs with `umask 0022`, `TZ=UTC`, `LC_ALL=C`, and `COPYFILE_DISABLE=1`, copies `Tree` inputs without dereferencing symlinks (`cp -RP`), and normalizes all staged modes (`0755` for directories and user-executable regular files, `0644` for non-executable regular files; symlinks left untouched).
- **Archive headers**:
  - **GNU `tar`**: `--format=gnu --sort=name --mtime='UTC 1970-01-01' --owner=0 --group=0 --numeric-owner --no-acls --no-selinux --no-xattrs`.
  - **BSD `tar` (`bsdtar` / libarchive)**: epoch-0 mtimes (`touch -h -t 197001010000` where supported), bytewise-sorted NUL-delimited entry list (`LC_ALL=C find ... -print0 | sort -z`), and `--no-xattrs --no-mac-metadata --no-fflags --uid=0 --gid=0 --uname= --gname= -n --null -T`.
  - **Gzip compression**: pipes through `gzip -n` so the gzip header carries `mtime=0` and omits `FNAME`.
- **Cross-implementation note**: GNU `tar` and `bsdtar` each produce byte-identical archives across runs, umasks, mtimes, and host permissions, though their USTAR octal header padding differs slightly; the resolved runtime toolchain therefore remains part of the action's cache identity.

### `oci_image`

- **Pure-Rust, daemonless assembly**: `oci_image` runs purely in-process over CAS blobs (no Docker daemon, no host filesystem reads, no external `tar`/`gzip` tools), producing byte-identical `.oci.tar` archives across macOS and Linux.
- **Analysis-time canonicalization**: Layer inputs (`srcs` + routed `deps`) share the same path normalization, deterministic sorting, exact-duplicate deduplication, and conflict/file-as-directory checks as `tar_pkg`, plus reserved base-staging collision checks. `exposed_ports` (a set in OCI image config JSON) is sorted and deduplicated; `env` and `labels` are stored in sorted `BTreeMap`s.
- **Archive & metadata headers**: Fixed `1970-01-01T00:00:00Z` config/history timestamps, `uid=0`/`gid=0`/`mtime=0` USTAR/PAX tar headers, canonical `0755`/`0644` modes, sorted ancestor directory and blob entries, and fixed gzip headers (`mtime=0`, Unix OS byte `3`).

## Python environment metadata

The relocatable `python_workspace` installer removes volatile `uv_cache.json`
files. It also drops the corresponding rows from each wheel's `RECORD` and
refreshes SHA-256 and size columns for scripts and direct URLs it rewrote.
The cleanup uses paths known to the installer and never follows a filename from
a CSV row. See the [Click replay](benchmarks/determinism.md#click-follow-up-after-repairing-python-environment-metadata).
