# Opt-In Hermit Deterministic Execution Prototype

> **Status:** Experimental opt-in prototype for **Linux `x86_64` sealed actions only**.
> Unsupported platforms (macOS, Linux `aarch64`, Windows) **fail closed** with no
> emulation and no silent fallback. Prototype Hermit runs are marked
> `CachePolicy::NonCacheable` and do not populate or promote shared cache entries.

This document specifies how Anneal discovers, pins, confines, and invokes Meta's
[Hermit](https://github.com/facebookexperimental/hermit) (`hermit-run`) inside
Anneal's Linux `bubblewrap` sealed sandbox (`--execution-policy hermit`).

For Anneal's baseline sealed sandbox contract, see
[sandbox-contract.md](sandbox-contract.md).

## Pinned upstream version

The prototype is pinned in [scripts/hermit/pin.env](../scripts/hermit/pin.env) and
[crates/anneal-exec/src/hermit.rs](../crates/anneal-exec/src/hermit.rs) to the
crates.io core release **`hermit-run 0.5.0`**:

| Field | Pinned value |
|---|---|
| Crate & version | `hermit-run` `0.5.0` |
| Crates.io tarball SHA-256 | `e66b0f7abaa64ace00ee2c7d1db0afbd90ae391ca0e78052fdb5c535993ca544` |
| Upstream repository | `https://github.com/facebookexperimental/hermit` |
| Upstream source commit (`0.5.0`) | `7b16e1f62194609c48e8863064ab68fd1163fb25` |
| Reverie submodule commit | `ee9fbe258e39ca90983b840285f684e1bea1762c` |
| Backend | `ptrace` (included in core `0.5.0`; no DBT/LiteInst/SaBRe assets required) |

The flags emitted by `anneal_exec::hermit::Backend::wrap` were verified against
both `hermit-run 0.5.0` (`7b16e1f62194609c48e8863064ab68fd1163fb25`) and upstream
`main` (`4c9a1b5df8846975569e847f6a341cbaee447c59`).

## Configuration (explicit trusted pin)

Anneal **never** searches `PATH` for `hermit`. Opt-in discovery requires explicit
environment variables confining the binary and its runtime closure strictly to
immutable `/nix/store/<entry>` paths:

| Variable | Required | Contract |
|---|---|---|
| `ANNEAL_HERMIT_BIN` | Yes | Absolute path under `/nix/store/<entry>/...` to the executable `hermit` binary. Must contain no `.` or `..` components, must canonicalize inside `/nix/store/<entry>`, and must be an executable regular file. |
| `ANNEAL_HERMIT_SHA256` | Yes | 64-character hex SHA-256 digest of the canonical `ANNEAL_HERMIT_BIN` file bytes. Verified on every discovery call; mismatches fail closed. |
| `ANNEAL_HERMIT_ROOTS` | Recommended (required for dynamically linked Nix binaries) | Colon-separated list of exact `/nix/store/<entry>` read-only closure roots to mount into `bubblewrap`. Every entry must exist, be an exact store root (not `/nix/store` wholesale and not a subdirectory), and stay within `/nix/store` after symlink resolution. Must include the store root(s) of `ANNEAL_HERMIT_BIN` and its canonical target. When unset/empty, only the binary's own store root(s) are mounted (sufficient only for a static/self-contained binary). |

### Installing and pinning on Linux `x86_64`

Run on a **Linux `x86_64`** machine with Nix installed:

```bash
eval "$(scripts/hermit/install-nix.sh)"
```

`install-nix.sh`:
1. Refuses non-Linux or non-`x86_64` hosts immediately.
2. Downloads `hermit-run-0.5.0.crate` (or reads `ANNEAL_HERMIT_CRATE_ARCHIVE`) and
   verifies its exact SHA-256 (`e66b0f7abaa64ace00ee2c7d1db0afbd90ae391ca0e78052fdb5c535993ca544`).
3. Verifies `reverie-process` 0.5.0 against the upstream lockfile, applies the
   [sysfs adjustment](../scripts/hermit/prepare-source.py) described below and builds `hermit` (`--locked`) inside `nix-shell` with Nix `rustc`, `cargo`,
   `pkg-config`, `libunwind`, and `xz`.
4. Packages the binary into `/nix/store` using `autoPatchelfHook` so its ELF
   interpreter and `RPATH` reference **only** `/nix/store/...` libraries and Nix
   records its complete runtime closure.
5. Calls `scripts/hermit/print-env.sh` to check the ELF interpreter and ask
   that loader to resolve libraries inside `/nix/store`. Host `ldd` can use a
   different loader. The script emits shell `export` lines for `ANNEAL_HERMIT_BIN`,
   `ANNEAL_HERMIT_SHA256`, and `ANNEAL_HERMIT_ROOTS`.

If you already built a Nix-packaged `hermit` binary in `/nix/store`, emit its
pinned environment directly:

```bash
eval "$(scripts/hermit/print-env.sh /nix/store/<hash>-anneal-hermit-0.5.0/bin/hermit)"
```

## Exact wrapper invocation

Inside Anneal's Linux `bubblewrap` sandbox, `Backend::wrap(argv)` prepends:

```text
<canonical_hermit_bin>
  --backend=ptrace
  run
  --strict
  --epoch=2000-01-01T00:00:00Z
  --seed=0
  --sched-seed=0
  --sequentialize-threads
  --deterministic-io
  --cpu-profile=x86-64-v2
  --network=local
  --base-env=host
  --manifest=never
  --
  <action_argv...>
```

Why each flag is set:

- `--backend=ptrace`: explicitly selects Hermit's core deterministic ptrace
  backend (avoiding host-dependent backend selection or `/dev/kvm`).
- `--strict`: requires all deterministic defaults and fails closed (exit 122) on
  host-drawn inputs, signal-delivery contradictions, unsupported syscalls, or
  miscounting PMU branch counters.
- `--epoch=2000-01-01T00:00:00Z`: fixed RFC 3339 virtual-time start, aligned with
  `anneal_exec::normalize::SOURCE_DATE_EPOCH` (`946684800`) so both cooperative
  tools and raw clock syscalls (`clock_gettime`, `gettimeofday`, `time`) observe
  the exact same starting instant.
- `--seed=0` and `--sched-seed=0`: fixed deterministic PRNG and thread-scheduler
  seeds (never `--seed-from=SystemRandom` or `--chaos`).
- `--sequentialize-threads` and `--deterministic-io`: explicitly asserts
  deterministic thread scheduling and I/O completion ordering.
- `--cpu-profile=x86-64-v2`: fixed virtual CPUID table that binds no host CPU
  facts (unlike `auto` or `x86-64-v3`).
- `--network=local`: isolated local loopback network namespace (required by
  `--strict`; no host networking).
- `--base-env=host`: forwards the environment Hermit inherits **inside
  bubblewrap**, which Anneal has already scrubbed via `apply_canonical_env` and
  `normalize::environment` (and filtered against `LD_*` / `HERMIT_*` overrides in
  `ExecutionPolicy::prepare`). Using `--base-env=empty` would erase declared
  action `PATH` and tool variables.
- `--manifest=never`: prevents Hermit from writing run manifests into
  `$HOME/.cache/hermit` inside the action sandbox.

### Relaxed flags intentionally never emitted

`Backend::wrap` never emits any compatibility escape hatch, including:
`--no-namespace` / `--core-only`, `--unsafe-ignore-host-seccomp`,
`--allow-unsupported-syscalls`, `--no-sequentialize-threads`,
`--no-deterministic-io`, `--no-virtualize-time`, `--no-virtualize-cpuid`,
`--no-virtualize-metadata`, `--network=host`, `--max-timeslice=disabled`,
`--imprecise-timers`, `--chaos`, `--namespace-only` / `--lite`, `--strace-only`,
`--debug-futex-mode=external`, or `--seed-from=SystemRandom`.

## Host prerequisites and preflight

On Linux `x86_64`, `hermit::discover()` fails closed before launching actions if
any of the following preflight checks fail:

1. **OS / architecture**: must be `linux/x86_64`.
2. **Pin & closure**: `ANNEAL_HERMIT_BIN` must be an executable regular file
   confined to `/nix/store/<entry>` matching `ANNEAL_HERMIT_SHA256`, and all
   `ANNEAL_HERMIT_ROOTS` must be valid existing `/nix/store/<entry>` store roots
   covering the binary and its canonical target.
3. **No inherited seccomp filter**: `/proc/self/status` must report `Seccomp: 0`.
   Upstream Hermit refuses to start any guest under an inherited seccomp filter
   (exit 122), including default Docker/Podman profiles. In containers, pass
   `--security-opt seccomp=unconfined`.
4. **Binary probe**: `<hermit> --version` must exit 0 and identify a Hermit CLI.
5. **PMU branch-counter check**: `<hermit> host-capabilities --json` must exit 0
   and report `exact_branch_counter.present == true`.

Additional Linux host requirements enforced at execution time by the kernel and
Hermit:

- **Nested user/PID/mount/UTS/network namespaces**: allowed by
  `user.max_user_namespaces` and LSM policy. On Ubuntu 24.04 with
  `kernel.apparmor_restrict_unprivileged_userns=1`, an AppArmor profile permitting
  `userns` for `bwrap` and the pinned `hermit` store path may be required (see
  upstream Hermit `docs/USER_GUIDE.md`).
- **Parent-child `ptrace` and `seccomp(SECCOMP_SET_MODE_FILTER)`**: permitted by
  Yama (`kernel.yama.ptrace_scope` 0 or 1) and LSM policy.
- **Nested namespace setup**. Upstream Reverie mounts a fresh sysfs to
  conceal host network interfaces. Anneal omits `/sys` entirely. The installer
  patches the pinned dependency to skip that mount only when `/sys` is already
  absent. It preserves both mount and network namespaces, loopback setup and
  strict Hermit flags. An unmodified binary may fail with `ENOENT` or `EPERM`.
  Do not expose writable host sysfs to the sandbox. For offline source preparation,
  set `ANNEAL_REVERIE_CRATE_ARCHIVE` alongside `ANNEAL_HERMIT_CRATE_ARCHIVE`.

## Smoke test and unit tests

### On a supported Linux `x86_64` host

After installing and exporting `ANNEAL_HERMIT_BIN`, `ANNEAL_HERMIT_SHA256`, and
`ANNEAL_HERMIT_ROOTS`:

```bash
scripts/hermit/smoke.sh
```

The smoke script verifies the pin and host preflight, executes a guest probe
(`date -u`, `/dev/urandom`, `uname -n`, PID, `/work/probe.out`) twice inside fresh
Anneal CLI builds in `bubblewrap` sandboxes wrapped by strict Hermit, asserts
byte-identical outputs with virtualized timestamps starting at
`2000-01-01T00:00:*`, and runs the Rust `hermit` unit and integration tests.

### On macOS / ARM64 (or any unsupported host)

Run unit and fail-closed tests without building or emulating Hermit:

```bash
nix develop --command cargo test -p anneal-exec --lib hermit
nix develop --command cargo test -p anneal-exec --test hermit
```

These tests verify fail-closed OS/arch refusal on the host and exercise path
confinement, symlink-escape rejection, SHA-256 verification, Nix root closure
validation, identity stability, strict wrapper flag invariants, and preflight
parsers against temporary store fixtures.

## Limitations and honest boundaries

- **Platform requirements**. Anneal checks for Linux `x86_64`. A native x86-64
  KVM guest passed the [smoke test and corpus replay](nondeterminism-probes.md#linux-x86-64-replay-with-strict-hermit).
  Cross-architecture emulation is untested.
- **Hardware entropy**. The x86-64-v2 CPUID profile hides `RDRAND`, but a
  direct instruction still returned fresh random data on the tested CPU.
  See the [supplemental probe](../scripts/hermit/rdrand.sh).
- **No false determinism or cache-promotion guarantees**: Hermit runs are
  currently non-cacheable (`CachePolicy::NonCacheable`) and restricted to sealed,
  stateless actions with pinned toolchains and no network, local IPC, `LD_*`, or
  `HERMIT_*` environment overrides.
- **Hardware PMU availability and skid overshoots**: When host `perf_event_open`
  hardware counters are unavailable (common in VMs), `exact_branch_counter`
  reports `present: true` with evidence noting no branch counter is armed; Hermit
  still runs deterministically at syscall/futex boundaries, but CPU-bound loops
  receive fewer preemption points. When PMU counters are armed and a late timer
  interrupt (skid overshoot) occurs, Hermit fails closed with exit status 122.
- **Syscall coverage**: Upstream Hermit fails closed on unsupported Linux
  syscalls; arbitrary complex toolchains or programs invoking unsupported
  syscalls will fail rather than silently fall through to the host kernel.
- **Native validation required**. The installer and nested runtime need
  verification on each supported Linux x86-64 runner. ARM64 refusal tests
  cannot establish that the tracing runtime works on that machine.

- **Performance overhead**: `ptrace`-based syscall interception adds substantial
  overhead compared to native or plain-bubblewrap execution; this backend is
  strictly opt-in for targeted determinism testing and auditing.
