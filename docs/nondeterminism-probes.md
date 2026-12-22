# Nondeterminism Regression Corpus & Probes

Anneal includes a permanent, runnable nondeterminism regression corpus to
measure which nondeterministic host/runtime surfaces remain observable inside
sealed builds across execution policies (`standard`, `normalized`, `hermit`),
architectures, and operating systems.

## Design principles

1. **Real `BUILD.anneal` targets**: Every probe and control is a real sealed
   `genrule(..., deterministic = True)` in
   [`examples/determinism/BUILD.anneal`](../examples/determinism/BUILD.anneal).
   Using `deterministic = True` mirrors real cacheable build rules.
2. **Independent fresh workspaces and fresh stores**: For each replicate, the
   runner stages a fresh workspace copy in a distinct directory path and passes
   a brand-new empty `--store-dir`. Every replicate is verified to execute cold
   (`summary.executed >= 1`, `local_hits == 0`, `remote_hits == 0`); any cache
   hit fails the run as an `error`.
3. **Controlled host perturbations**: Between replicates, the runner varies:
   - workspace directory name (`ws-rep0-alpha`, `ws-rep1-bravo`, …) and store
     directory path;
   - source-file copy order (`asc`, `desc`, `rotated`) and source-file `mtime`
     offsets;
   - ambient host environment variables (`ANNEAL_DET_PERTURB`, `TZ`, `LC_ALL`,
     `LANG`, `SOURCE_DATE_EPOCH`, `PYTHONHASHSEED`) to verify whether host
     values leak through the sandbox;
   - inter-replicate wall-clock delay (`60 ms` by default).
4. **Measure rather than assert chance**: Nondeterminism probes are classified
   descriptively (`converged`, `diverged`, `unsupported`, or `error`). A
   probabilistic probe (such as thread lock order or `readdir` order on APFS)
   does not fail the suite merely because two runs happened to match. Only
   **stable controls** (`kind == "control"`) are required to converge; any
   control divergence or execution error exits with code `1`.
5. **Strict no unsupported-as-success**:
   - Every probe emits a Schema v1 JSON envelope (`status`: `"ok" |
     "unsupported" | "error"`). The runner inspects the envelope **before**
     comparing hashes: if any replicate reports `"unsupported"`, the probe
     verdict is strictly `unsupported` — never `converged`, even when all
     replicates produced identical output hashes.
   - Requesting `--policy hermit` on non-`x86_64` Linux (or requesting
     `normalized`/`hermit` against an `anneal` binary that predates
     `--execution-policy`) returns `policy_status: "unsupported"` and exits
     with code `3` rather than falling back to `standard`.
6. **No raw random data or host user paths in reports**: RNG probes hash
   sampled bytes with SHA-256 in-process and emit only the digest and byte
   counts. Runner reports contain only Anneal CAS SHA-256 output digests,
   verdicts, statuses, timings, and sanitized metadata (never raw random bytes
   or absolute host workspace paths).

## Layout

- [`examples/determinism/anneal.toml`](../examples/determinism/anneal.toml) —
  Standalone Anneal workspace configuration (`[toolchains]`).
- [`examples/determinism/BUILD.anneal`](../examples/determinism/BUILD.anneal) —
  23 real `genrule` targets (20 probes across 7 nondeterminism categories + 3
  stable controls) plus `//:probe_inputs`.
- [`examples/determinism/probes/py_probes.py`](../examples/determinism/probes/py_probes.py) —
  Stdlib-only Python probes and stable controls.
- [`examples/determinism/probes/hw_probe.c`](../examples/determinism/probes/hw_probe.c) —
  Self-contained C99 architecture- and CPU-feature-gated hardware probes with
  embedded FIPS 180-4 SHA-256.
- [`scripts/determinism/catalog.py`](../scripts/determinism/catalog.py) —
  Canonical catalog and static AST validator against `BUILD.anneal`.
- [`scripts/determinism/runner.py`](../scripts/determinism/runner.py) —
  Multi-replicate perturbation runner, CAS hash comparator, and JSON/table
  reporter.
- [`scripts/determinism/test_determinism.py`](../scripts/determinism/test_determinism.py) —
  Offline unit and invariant test suite (22 tests).

## Execution policies & CLI gating

Anneal's global `--execution-policy <standard|normalized|hermit>` controls how
much execution-time normalization or deterministic virtualization is applied:

| Policy | Meaning | Platform support | Runner behavior if CLI flag is absent |
|---|---|---|---|
| `standard` | Default sealed execution boundary (`docs/sandbox-contract.md`). | Linux & macOS | Omits `--execution-policy` (`omitted_default_standard`) since `standard` is the default. |
| `normalized` | Opts into fixed `SOURCE_DATE_EPOCH` and canonical `TZ`/locale normalization. | Linux & macOS (when CLI supports flag) | Fails closed with `policy_status="unsupported"` (exit `3`). |
| `hermit` | Strict deterministic execution (virtualized clocks, RNG, scheduling, trapped CPU counters). | **x86-64 Linux only** | Fails closed with `policy_status="unsupported"` (exit `3`) on all non-x86-64 Linux hosts or when CLI/runtime lacks support. |

Exit codes from `scripts/determinism/runner.py`:

- `0` — Policy supported, all stable controls converged, zero execution errors
  (probe verdicts are reported as measurements).
- `1` — One or more stable controls failed to converge, an execution/schema/cold-cache
  error occurred, or `--fail-on-unsupported-probes` was passed with unsupported
  probes present.
- `2` — Invalid CLI arguments, missing binary, or corpus validation error.
- `3` — Requested execution policy is unsupported on this host or binary.

## Probe and control catalog

| Target | Category | Kind | Arch gate | Signal measured |
|---|---|---|---|---|
| `//:time_wall_clock` | `time` | probe | — | Raw `time.time_ns()` and `CLOCK_REALTIME` |
| `//:time_monotonic` | `time` | probe | — | `time.monotonic_ns()`, `perf_counter_ns()`, `process_time_ns()`, `CLOCK_MONOTONIC` |
| `//:time_source_date_epoch` | `time` | probe | — | `SOURCE_DATE_EPOCH` + `TZ`/`LC_ALL`/`LANG` (falls back to `time.time_ns()` when unset) |
| `//:rng_os_api` | `rng` | probe | — | `os.urandom(32)`, `secrets.token_bytes(32)`, and `os.getrandom`/`getentropy` (SHA-256 hashed) |
| `//:rng_dev_urandom` | `rng` | probe | — | Direct 32-byte read from `/dev/urandom` (SHA-256 hashed) |
| `//:rng_unseeded_prng` | `rng` | probe | — | Unseeded `random.Random()`, `uuid.uuid4()`, randomized `hash(str)` (SHA-256 hashed) |
| `//:fs_inode_mtime` | `fs` | probe | — | `stat` metadata (`st_ino`, `st_dev`, `st_mtime_ns`, `st_ctime_ns`, `st_birthtime_ns`) on staged input and fresh temp file/dir |
| `//:fs_readdir_order` | `fs` | probe | — | Raw unsorted `os.listdir()` order on staged `inputs/` and 24 scratch files |
| `//:fs_sandbox_paths` | `fs` | probe | — | Observed `cwd`, `realpath(".")`, `HOME`, `TMPDIR`, and `PWD` inside sandbox |
| `//:proc_pid` | `process_env` | probe | — | `getpid`, `getppid`, `getpgrp`, and `getsid` |
| `//:proc_host_identity` | `process_env` | probe | — | `gethostname`, `uname`, `uid`/`gid`, and `cpu_count` |
| `//:env_host_perturbation` | `process_env` | probe | — | Allowlisted env inspection (`ANNEAL_DET_PERTURB`, `TZ`, `LC_ALL`, `LANG`, `SOURCE_DATE_EPOCH`, `PYTHONHASHSEED`, `USER`, `HOSTNAME`, `TERM`) |
| `//:subproc_fanout` | `subprocess` | probe | — | 6 concurrent child processes: PIDs and asynchronous `waitpid` completion order |
| `//:subproc_pipe_interleave` | `subprocess` | probe | — | 6 concurrent children writing 16 lines each into a shared POSIX pipe |
| `//:threads_race_order` | `threads` | probe | — | 8 threads x 12 rounds recording synchronized lock-acquisition order |
| `//:threads_native_id` | `threads` | probe | — | `threading.get_ident()`, `threading.get_native_id()`, and worker join order |
| `//:hw_x86_rdtsc` | `hardware` | probe | `x86_64` | x86-64 `RDTSC` cycle counter |
| `//:hw_x86_rdrand` | `hardware` | probe | `x86_64` | x86-64 `RDRAND` gated by `CPUID` leaf 1 ECX bit 30 (SHA-256 hashed) |
| `//:hw_arm64_cntvct` | `hardware` | probe | `arm64` | ARM64 `CNTVCT_EL0` virtual counter register |
| `//:hw_arm64_rndr` | `hardware` | probe | `arm64` | ARM64 ARMv8.5 `RNDR` gated by `FEAT_RNG` (`sysctl`/`AT_HWCAP2`, SHA-256 hashed) |
| `//:control_pure_hash` | `control` | control | — | Sorted SHA-256 digest of `//:probe_inputs` |
| `//:control_seeded_prng` | `control` | control | — | Explicitly seeded `random.Random(0x5EED1234)` (1024 words, SHA-256 hashed) |
| `//:control_canonical_tar` | `control` | control | — | Canonical USTAR archive (`mtime=0`, `uid=0`, `gid=0`, sorted) of `//:probe_inputs` |

## Usage

### Run offline unit & catalog tests

No network access or nested Anneal sandbox execution is required:

```sh
nix develop --command python3 -B -m unittest discover -s scripts/determinism -p "test_*.py" -v
```

### List or statically validate the corpus

```sh
nix develop --command python3 -B scripts/determinism/runner.py --list
nix develop --command python3 -B scripts/determinism/runner.py --validate-only
```

### Run the live corpus on macOS (`standard` or `normalized`)

```sh
# Standard policy (2 independent fresh workspaces + fresh stores)
nix develop --command python3 -B scripts/determinism/runner.py \
  --anneal target/debug/anneal \
  --policy standard \
  --replicates 2

# Compare standard vs normalized and save a sanitized JSON report
nix develop --command python3 -B scripts/determinism/runner.py \
  --anneal target/debug/anneal \
  --policy standard,normalized \
  --replicates 2 \
  --json-out /tmp/determinism-report.json

# Filter by category or probe ID
nix develop --command python3 -B scripts/determinism/runner.py \
  --anneal target/debug/anneal \
  --category time,hardware,control

# Verify strict unsupported exit code (3) for hermit on non-x86_64 Linux
nix develop --command python3 -B scripts/determinism/runner.py \
  --anneal target/debug/anneal \
  --policy hermit
```

### Build a single target directly

```sh
nix develop --command ./target/debug/anneal \
  --workspace-root examples/determinism \
  --store-dir local \
  --exec-mode hermetic \
  build //:control_pure_hash
```

## Observed macOS (`darwin/arm64`) results

Measured against `target/debug/anneal` inside `nix develop` on Apple Silicon
macOS (`darwin/arm64`, 2 replicates with independent fresh workspaces, fresh
stores, and host perturbations):

| Target | Category | `standard` (`cli_mode=explicit_flag`) | `normalized` (`cli_mode=explicit_flag`) | Notes |
|---|---|---|---|---|
| `time_wall_clock` | `time` | `diverged` (2/2) | `diverged` (2/2) | Raw `CLOCK_REALTIME` advances across runs. |
| `time_monotonic` | `time` | `diverged` (2/2) | `diverged` (2/2) | Raw monotonic / CPU counters advance. |
| `time_source_date_epoch` | `time` | **`diverged` (2/2)** | **`converged` (1/2)** | `standard` leaves `SOURCE_DATE_EPOCH` unset; `normalized` pins `SOURCE_DATE_EPOCH` + `TZ`/locale so output converges. |
| `rng_os_api` | `rng` | `diverged` (2/2) | `diverged` (2/2) | OS CSPRNG (`os.urandom`, `secrets`, `getentropy`). |
| `rng_dev_urandom` | `rng` | `diverged` (2/2) | `diverged` (2/2) | Direct `/dev/urandom` read. |
| `rng_unseeded_prng` | `rng` | `diverged` (2/2) | `diverged` (2/2) | Implicitly seeded PRNG, `uuid4`, and hash randomization. |
| `fs_inode_mtime` | `fs` | `diverged` (2/2) | `diverged` (2/2) | Distinct APFS inodes and file creation `mtime_ns`. |
| `fs_readdir_order` | `fs` | `converged` (1/2) | `converged` (1/2) | APFS returns directory entries in canonical B-tree order; Linux `ext4`/`tmpfs` may diverge. |
| `fs_sandbox_paths` | `fs` | `diverged` (2/2) | `diverged` (2/2) | macOS Seatbelt lacks mount namespaces, so `cwd`/`HOME`/`TMPDIR` vary per sandbox (normalized to `/work`, `/home/anneal`, `/tmp` on Linux Bubblewrap). |
| `proc_pid` | `process_env` | `diverged` (2/2) | `diverged` (2/2) | macOS has no PID namespace isolation. |
| `proc_host_identity` | `process_env` | `converged` (1/2) | `converged` (1/2) | Stable across runs on the same host (would vary across machines/kernels). |
| `env_host_perturbation` | `process_env` | `converged` (1/2) | `converged` (1/2) | Sealed sandbox scrubbed all host env perturbations (`ANNEAL_DET_PERTURB`, host `TZ`, `LC_ALL`, `SOURCE_DATE_EPOCH`, `PYTHONHASHSEED`). Digest differs between `standard` and `normalized` because `normalized` injects fixed `SOURCE_DATE_EPOCH`. |
| `subproc_fanout` | `subprocess` | `diverged` (2/2) | `diverged` (2/2) | Child PIDs and completion ordering vary. |
| `subproc_pipe_interleave` | `subprocess` | `diverged` (2/2) | `diverged` (2/2) | Concurrent pipe writes interleave nondeterministically. |
| `threads_race_order` | `threads` | `diverged` (2/2) | `diverged` (2/2) | OS thread lock-acquisition order varies. |
| `threads_native_id` | `threads` | `diverged` (2/2) | `diverged` (2/2) | Thread identifiers and join order vary. |
| `hw_x86_rdtsc` | `hardware` | `unsupported` (1/2) | `unsupported` (1/2) | Architecture-gated (`requires x86_64 architecture for RDTSC`); strictly never marked `converged`. |
| `hw_x86_rdrand` | `hardware` | `unsupported` (1/2) | `unsupported` (1/2) | Architecture-gated (`requires x86_64 architecture for RDRAND`). |
| `hw_arm64_cntvct` | `hardware` | `diverged` (2/2) | `diverged` (2/2) | Live ARM64 `CNTVCT_EL0` virtual counter register. |
| `hw_arm64_rndr` | `hardware` | `unsupported` (1/2) | `unsupported` (1/2) | Runtime feature-gated (`CPU/OS does not advertise ARMv8.5 FEAT_RNG (RNDR)`). |
| `control_pure_hash` | `control` | `converged` (1/2) | `converged` (1/2) | Identical CAS digest across all runs and policies (`0fcf1116249a…`). |
| `control_seeded_prng` | `control` | `converged` (1/2) | `converged` (1/2) | Identical CAS digest across all runs and policies (`dfa8990432d8…`). |
| `control_canonical_tar` | `control` | `converged` (1/2) | `converged` (1/2) | Identical CAS digest across all runs and policies (`4ec2436bbb84…`). |

Summary counts on `darwin/arm64`:

- `standard`: `controls=3/3 converged (failed=0)`, `probes: diverged=14, converged=3, unsupported=3, errors=0` (exit `0`).
- `normalized`: `controls=3/3 converged (failed=0)`, `probes: diverged=13, converged=4, unsupported=3, errors=0` (exit `0`).
- `hermit`: `policy_status=unsupported`, `cli_mode=unsupported_platform` (`hermit policy is strictly x86_64 Linux only (host is darwin/arm64)`), exit `3`.

## Linux ARM64 replay

The same 23 targets ran twice per policy in independent workspaces and stores
under Bubblewrap with `--require-enforced`. All three controls converged under
each policy. Standard execution produced 12 divergent, five matching and three
unsupported probes. Normalized execution produced 11 divergent, six matching
and three unsupported probes. The epoch-aware probe changed from divergent to
matching. No probe reported an execution error. The CI gate checks the controls
and execution errors. Race outcomes can change between runs.

## Linux x86-64 replay with strict Hermit

The [recorded results](benchmarks/history.zip "ZIP member hermit-x86_64.json") cover two fresh builds
per target and policy with `--require-enforced` on an Intel i7-8700K. A
four-vCPU, networkless KVM guest ran Linux 7.0.0-48-generic. The host's
Ubuntu AppArmor policy restricted nested namespaces inside Bubblewrap, so
the test ran in the guest without changing host policy. All three controls
matched under each policy. The table counts the remaining 20 probes.

| Policy | Matched | Diverged | Unsupported | Errors |
| --- | ---: | ---: | ---: | ---: |
| Standard | 5 | 13 | 2 | 0 |
| Normalized | 6 | 12 | 2 | 0 |
| Hermit 0.5.0 | 17 | 0 | 3 | 0 |

Both ARM probes were unavailable throughout. Under Hermit, raw clocks,
system randomness, thread and subprocess probes, file metadata and `RDTSC`
matched across builds. The strict CLI smoke test passed. CPUID faulting was
available, but Hermit reported no armed hardware branch counter. These
measurements cover one machine and two schedules. Host compilation overlapped
the baseline runs, so their timings are unsuitable for measuring overhead.

**Direct hardware randomness still diverged.** Hermit's x86-64-v2 profile
hides the RDRAND feature bit. The normal feature-gated probe therefore
reported unsupported. A [supplemental test](../scripts/hermit/rdrand.sh)
issued the instruction directly, hashing 32 bytes inside each sealed action.
All three fresh Hermit builds produced distinct hashes, as did the three
normalized builds. A program can use that instruction even when the virtual
CPU reports it absent. Keep Hermit guest results out of shared caches.

To repeat the supplemental measurement on Linux x86-64, configure the
[Hermit backend](hermit.md) and run the following in the Nix development shell.
Each output line contains the policy, trial number and SHA-256 digest. A CPU
that traps the instruction fails the probe instead of reporting a match.

```sh
ANNEAL_BIN=target/debug/anneal scripts/hermit/rdrand.sh
```

## Limitations

- **Platform enforcement grades**: On macOS, Seatbelt is `loud-best-effort`
  (no Linux mount/PID/UTS namespaces), so `--require-enforced` is not enabled
  by default in the runner on macOS. Pass `--require-enforced` on Linux CI
  hosts where Bubblewrap enforcement is expected.
- **`hermit` availability**: `hermit` requires an `x86_64` Linux host with the
  deterministic execution runtime installed; it cannot be executed on macOS or
  `arm64` hosts and is strictly rejected with exit code `3`.
- **Filesystem-dependent probes**: `fs_readdir_order` converges on macOS APFS
  because APFS maintains sorted directory indices. Detecting unsorted `readdir`
  nondeterminism requires running the same corpus on a hash-indexed or
  insertion-order Linux filesystem (`ext4`, `tmpfs`, `overlayfs`).
- **Probabilistic concurrency probes**: `threads_race_order`,
  `subproc_pipe_interleave`, and `subproc_fanout` depend on OS scheduling. Two
  replicates usually diverge under `standard`, but occasional convergence is
  statistically possible and is therefore reported as a measurement rather than
  an assertion failure. Use `--replicates 3` or higher to increase sensitivity.
- **Same-host identity**: `proc_host_identity` converges when all replicates run
  on the same machine; cross-host divergence (different kernel versions, CPU
  counts, or hostnames outside Linux UTS isolation) requires comparing reports
  captured on distinct hosts.
