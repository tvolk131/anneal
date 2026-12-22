# Sealed Sandbox Contract

> **Status:** Normative current contract, last reconciled December 16, 2026.
> Platform guarantees are intentionally graded. Linux `Enforced`, macOS
> `LoudBestEffort`, and fallback `Unenforced` are not interchangeable claims.
> For the formal deterministic execution contract (inputs/outputs/state, TCB,
> accidental vs. adversarial threat model, observable channels, cache promotion,
> and `--execution-policy standard|normalized|hermit`), see
> [`deterministic-execution.md`](deterministic-execution.md).

This is the contract rule authors can rely on when they choose
`ExecutionMode::Sealed`. It describes the observable boundary Anneal provides; rule
authors are still responsible for writing actions that are deterministic given this
boundary.

See [`sandboxing.md`](sandboxing.md) for the implementation mechanics and warm-sandbox details.

## Execution modes

| Mode | Contract |
|---|---|
| `Sealed` | Hermetic execution boundary. Cacheable actions must use this mode. Linux provides strict filesystem visibility (`Enforced`); macOS provides environment hermeticity, network denial, and a Seatbelt filesystem policy (`LoudBestEffort`), not Linux-style namespace hermeticity; unsupported platforms record `Unenforced`. |
| `Permeable` | Environment is scrubbed and file descriptors are hardened like sealed mode, but the process runs without OS filesystem/network isolation. `LocalIpc != None` fails closed. Not cacheable (`CacheTier::None`). |
| `Native` | Direct host execution. Inherits the host environment and stdio and applies no sandbox isolation. `LocalIpc != None` fails closed. Not cacheable (`CacheTier::None`). |

### Built-in in-process actions

Three built-in action shapes execute directly in-process in `anneal-exec` without spawning a sandboxed subprocess:

- `oci_image` (`OciImageSpec`) and `zip_extract` (`ZipExtractSpec`): pure-Rust CAS-to-CAS operations with zero host filesystem reads, zero subprocesses, zero network access, and fixed canonical metadata. They are graded `EnforcementGrade::Enforced` and `CacheTier::Promotable` on every platform.
- Native fixed-output fetches (`fetch_url` with `CachePolicy::FixedOutput`): in-process TLS downloads verified against the declared SHA-256 or SHA-512 pin before CAS admission; the cryptographic pin is the integrity boundary (`CacheTier::Promotable`).

## Linux sealed contract

Linux sealed actions run through `bubblewrap` (`bwrap`, resolved from host `PATH`). A missing or unusable `bwrap` fails closed before the action command starts (`BubblewrapNotFound` / `BubblewrapProbeFailed`).

The command sees these guest paths:

| Path | Visibility |
|---|---|
| `/work` | The prepared action working tree. Writable except for ordinary declared inputs, which are overmounted read-only, and read-only `ArtifactKind::Tree` inputs (including Cargo fetch-mode `vendor/` tree sets), which are bind-mounted read-only from shared store views. Inputs explicitly declared as writable are private copies and may be mutated without changing the CAS blob. `PWD` points here or to a subdirectory under it. |
| `/home/anneal` | Private writable `HOME`. |
| `/tmp` | Private writable `TMPDIR` (and `/tmp/asvc` when `LocalIpc != None`). |
| `/.anneal-test-deps` | Optional [Linux test dependency view](cargo-check.md#sharing-compiled-dependencies-on-linux). Read-only during compilation and privately writable through OverlayFS during testing. |
| `/dev/shm` | Private writable tmpfs. |
| `/etc/passwd`, `/etc/group` | Synthetic Anneal-owned account files for UID/GID `1000`; not host `/etc`. |
| `/etc/hosts` | Synthetic loopback-only hosts file (`127.0.0.1 localhost`, `::1 localhost`), mounted only when `LocalIpc::PrivateLoopback` is requested. |
| declared toolchain roots | Mounted read-only at their declared absolute paths. |
| `anneal-rustc-wrapper` mounts *(when active)* | Read-only wrapper binary, one bound Unix socket under `/tmp`, and host dynamic-linker roots (`/lib`, `/lib64`, `/usr/lib`, `/usr/lib64`, `/etc/ld.so.cache`) if present and not already mounted by a toolchain. |
| `/proc` | Private proc mount, but still exposes kernel/process information. |
| `/dev` | Bubblewrap-created device tree, including private `/dev/pts` and `/dev/shm`. Device availability is not a determinism guarantee. |

Everything else is absent unless it is contained in a declared toolchain root (or an active `rustc_cache` host dynamic-linker mount). In particular, sealed actions using a closure-complete Nix manifest without `rustc_cache` do not get implicit access to host `/bin`, host `/etc`, `/var`, `/opt`, `/root`, or undeclared `/nix/store` paths.

A large action can exceed Bubblewrap's 9,000-argument limit with three
arguments per read-only bind. At that limit Anneal groups input-only
subdirectories into read-only mounts. Keep scratch writes under `TMPDIR` and
declare output paths explicitly. Parents of declared writes, snapshots and
independent tree mounts stay separate. A flat list of thousands of files in
the working root may still exceed the limit.

The Linux wrapper also:

- denies network by default with a private network namespace (`--unshare-net`);
- allows host network only when the action carries `network = true` (used for fixed-output fetches and explicitly networked actions, which cap at `CacheTier::Local` unless pin-verified);
- supports scoped `LocalIpc` inside `--unshare-net`: `LocalIpc::UnixSockets` creates `/tmp/asvc` (`ANNEAL_SERVICE_SOCK_DIR`) with no host network; `LocalIpc::PrivateLoopback` adds synthetic `/etc/hosts` for isolated loopback (`127.0.0.1` / `::1`) inside the private network namespace;
- disconnects parent stdin (`/dev/null`), pipes stdout/stderr, and marks inherited file descriptors above stderr close-on-exec (`FD_CLOEXEC`) before launching `bwrap`;
- isolates the child in its own Unix process group (`setpgid(0, 0)`) and passes `--die-with-parent`;
- sets hostname to `anneal`;
- drops effective Linux capabilities (`--cap-drop ALL`);
- starts a new session (`--new-session`);
- isolates PID, IPC, UTS, and user namespaces;
- sets UID, GID, and supplementary groups to `1000`;
- asks bubblewrap to isolate cgroup namespaces when the host supports it (`--unshare-cgroup-try`).

Current Linux non-goals and visible surfaces (see [`deterministic-execution.md`](deterministic-execution.md#8-observable-channels-inventory) for the full channel inventory):

- Cgroup namespace isolation is best-effort for host compatibility.
- Kernel version, CPU count, wall-clock/monotonic time, thread scheduling, `/proc`, `/proc/self/mountinfo`, `/proc/self/cgroup`, `/dev/null`, and `/dev/urandom` remain observable under default `standard` execution. Rule authors must not depend on them unless the rule is marked `NonCacheable` or otherwise fenced.
- `bwrap` itself is currently resolved from host `PATH` without a content hash.

## macOS sealed contract

macOS sealed actions use `/usr/bin/sandbox-exec`.

Guaranteed (`EnforcementGrade::LoudBestEffort`):

- environment is scrubbed and rebuilt from canonical values plus declared action env;
- IP networking is denied unless the action carries `network = true` or `LocalIpc::HostLoopback`;
- Unix domain sockets work only under the action's own sandbox root, `HOME` and `TMPDIR`. Host Unix sockets remain denied. `LocalIpc::UnixSockets` adds a private socket directory (`ANNEAL_SERVICE_SOCK_DIR`);
- tests get a private `TMPDIR` named `/private/tmp/anneal-tmp-*`, removed after the run, so socket paths fit macOS's 104-byte limit;
- `LocalIpc::PrivateLoopback` **fails closed** (`IsolatedLoopbackUnavailable`) because macOS Seatbelt has no private network namespace;
- `LocalIpc::HostLoopback`, requested by [`test_network = "loopback"`](#tests-that-use-localhost), allows this machine's own addresses and is accepted only on uncached tests;
- parent stdin is disconnected and inherited file descriptors above stderr are marked close-on-exec before launching `sandbox-exec`;
- undeclared host file content reads and writes are denied by a generated deny-by-default Seatbelt profile;
- ancestor repository markers (`.git`, plus `Cargo.toml`, `.cargo/config`, `.cargo/config.toml` for Rust actions) above the sandbox root return `ENOENT` on metadata lookup;
- when `test_vendor` reuse is active, writes to `vendor/` are explicitly denied;
- when `anneal-rustc-wrapper` is active, only the wrapper binary (read) and its single Unix socket literal (outbound/read/write) are allowed;
- the prepared sandbox root, private `HOME`, and private `TMPDIR` are writable;
- declared toolchain roots and a narrow Darwin runtime allowlist are readable.

Not guaranteed:

- Linux-style mount namespace isolation. Denied host paths remain visible as metadata (`(allow file-read-metadata (subpath "/"))` except the ancestor markers above), host sandbox paths appear in `PWD`/`HOME`/`TMPDIR`, and the Darwin runtime allowlist exposes `/System`, `/Library`, `/usr/lib`, `/usr/share`, `/private/var/db`, `/private/var/select`, `/private/etc/ssl`, Rosetta OAH paths (when present), `sysctl-read`, Mach lookups, POSIX/SysV IPC, and standard `/dev/*` devices.
- read-only bind-mount enforcement for declared input paths via Seatbelt. Store-corruption safety on macOS comes from APFS `clonefile` copy-on-write clones plus read-only file permissions for ordinary inputs, and private copies for writable inputs.
- Cross-machine cache promotion: macOS sealed actions cap at `CacheTier::Local` (except `FixedOutput` and built-in `oci_image`/`zip_extract`) and fail closed under `--require-enforced`.

Hard filesystem hermeticity requires running on Linux.

## Tests that use localhost

Set `test_network = "loopback"` on a `cargo_workspace`, `npm_workspace`,
`pnpm_workspace`, `python_workspace` or `command_test` whose tests open TCP or
UDP ports on localhost. It applies to every test of that target, never to its
builds, and external hosts and DNS stay unreachable.

| | Linux | macOS |
|---|---|---|
| Localhost | Private to the sandbox | Shared with the host |
| Other services on this machine | Unreachable | Reachable, including through its LAN address |
| Test results | Cached as usual | Never cached |

macOS has no network namespaces, so a passing test may have used a database or
server that Anneal cannot see. Reusing that result later could hide a failure.
A test that listens on `0.0.0.0` may also be reachable from other machines, as
it is when run natively.

Tests that only use Unix sockets need no setting. Linux tests can already use
`127.0.0.1` without it. The setting adds the `localhost` name there.

## Environment contract

For `Sealed` and `Permeable`, Anneal clears the inherited host environment, then sets the `standard` baseline:

| Variable | Value |
|---|---|
| `PATH` | `/usr/bin:/bin:/usr/sbin:/sbin`, unless the action declares `PATH` |
| `LANG` | `C.UTF-8` |
| `LC_ALL` | `C.UTF-8` |
| `TZ` | `UTC` |
| `TERM` | `dumb` |
| `USER` | `anneal` |
| `HOSTNAME` | `anneal` |
| `SHELL` | `/bin/sh` |
| `HOME` | sandbox-private home path (`/home/anneal` on Linux sealed) |
| `TMPDIR` | sandbox-private temp path (`/tmp` on Linux sealed) |
| `PWD` | sandbox working directory (`/work[/subdir]` on Linux sealed) |

Declared action environment variables (`Action::env`) are layered on top and enter `ActionIdentity`. When scoped local IPC or `anneal-rustc-wrapper` is active, Anneal also injects `ANNEAL_SERVICE_SOCK_DIR` and/or `RUSTC_WRAPPER`, `ANNEAL_RUSTC_CACHE_SOCK`, `ANNEAL_RUSTC_SLOT_SOCK`, `ANNEAL_RUSTC_SANDBOX_ROOT`, `ANNEAL_RUSTC_IDENTITY`, `ANNEAL_MACRO_CONTEXT`, and optional `ANNEAL_VENDOR_MACRO_CONTEXT`.

For Linux sealed actions, bare commands such as `sh` must declare at least one toolchain/runtime and an explicit `PATH`. Absolute commands must live under a declared toolchain read-only root. Relative commands with a slash, such as `./tool`, are allowed only when the executable is present in the prepared working tree.

### Execution policy

The [execution contract](deterministic-execution.md) defines the default
`standard` policy, cooperative `normalized` defaults and the experimental
Linux x86-64 `hermit` runtime inside Bubblewrap. The selected policy cannot
upgrade the platform's sandbox grade. Hermit requires an enforced sandbox
and runs supported guest actions without the compiler cache socket.

## Toolchain contract

A `Toolchain` has two jobs:

- **identity:** its resolved identity, `bin_dirs`, and `read_only_roots` enter `ActionIdentity`;
- **availability:** its declared read-only roots are mounted into Linux sealed actions (and allowed read-only in macOS Seatbelt profiles).

First-party rules resolve toolchains across three precedence tiers (see [`toolchains.md`](toolchains.md)):

1. **Tier 1 — Nix manifest (`ANNEAL_TOOLCHAIN_MANIFEST`):** Closure-complete `/nix/store/...` roots and declared environment variables. Anneal parses the manifest once per process, validates that tool paths and symlink targets remain within declared `/nix/store/...` roots, and derives identity from the resolved paths plus closure roots.
2. **Tier 2 — Workspace `anneal.toml` pinned archives/roots:** SHA-256 hash-pinned archives/sysroots unpacked into the toolchain cache (portable `archive:<sha256>;...` identity) or explicit local roots. If `[toolchains.posix-runtime]` is omitted in a Tier 2 workspace, Anneal resolves minimal base utilities from `/bin` and `/usr/bin` (`sys-posix:` identity). **Linux TCB note:** Tier 2 archives and `sys-posix:` mount standard Linux dynamic-linker/system roots (`/bin`, `/usr/bin`, `/lib`, `/lib64`, `/usr/lib`, `/usr/lib64`, `/usr/libexec`, `/etc/alternatives`, `/etc/ld.so.cache`), so host OS library consistency remains in the TCB unless Tier 1 Nix closures are used.
3. **Tier 3 — Explicit local-only host discovery (`--host-toolchains`, `ANNEAL_HOST_TOOLCHAINS=1`, or `provider = "host"`):** Probes host `PATH` and always prefixes identity with `host:`. Actions using any `host:` toolchain are structurally capped at `CacheTier::Local` and rejected under `--require-enforced`.

If none of these tiers resolves a required toolchain, analysis fails closed with a configuration error. Anneal never silently discovers tools from ambient `PATH`.

Custom callers constructing `Toolchain` directly are responsible for declaring a complete runtime closure; the Linux sandbox only mounts the roots it is given.

## Rule author obligations

Rule authors must:

- declare every input the action may read;
- declare every output the action is expected to produce;
- declare toolchain/runtime roots and set an explicit `PATH` for bare commands;
- use fixed-output actions for network fetches and pin the expected SHA-256 or SHA-512 digest;
- write rules that are deterministic relative to the documented visible surfaces;
- mark actions `NonCacheable` when their outputs are not reproducible under this contract.

Sealing establishes the action's declared input boundary at the platform's enforcement grade. It does not by itself prove that outputs are deterministic, does not make Anneal a security sandbox against adversarial code, and cannot compensate for an omitted identity field.

## Guarantee-to-test map

| Guarantee or documented surface | Linux test (`crates/anneal-exec/tests/`) |
|---|---|
| Undeclared host files cannot be read | `linux_sandbox::sealed_action_cannot_read_host_paths_outside_the_sandbox_root` |
| Undeclared host paths cannot be written | `linux_sandbox::sealed_action_cannot_write_host_paths_outside_the_sandbox_root` |
| Symlinks cannot escape to hidden host paths | `linux_sandbox::sealed_action_cannot_escape_through_symlink_to_host_path` |
| Network namespace is private by default | `linux_sandbox::sealed_action_gets_a_private_network_namespace_by_default` |
| Host loopback services cannot be reached by default | `linux_sandbox::sealed_action_cannot_connect_to_host_loopback_by_default` |
| Fixed-output/network-capable actions can reach host loopback | `linux_sandbox::fixed_output_action_with_network_capability_can_reach_host_loopback` |
| Private loopback isolates from host with synthetic `/etc/hosts` and socket dir | `linux_sandbox::private_loopback_isolates_from_host_while_providing_synthetic_hosts_and_sock_dir` |
| Parent file descriptors are not inherited | `sandbox_fds::sealed_action_does_not_inherit_parent_file_descriptors` |
| Parent stdin is not inherited | `sandbox_fds::sealed_action_gets_null_stdin_instead_of_parent_stdin` |
| Only declared roots and sandbox roots are visible | `linux_sandbox::sealed_action_only_sees_declared_roots_plus_sandbox_roots` |
| Private home, temp, and work paths are stable | `linux_sandbox::sealed_action_gets_private_home_tmp_and_work_paths` |
| Hostname is fixed and effective capabilities are dropped | `linux_sandbox::sealed_action_has_fixed_hostname_and_no_effective_capabilities` |
| UID/GID/group identity is normalized | `linux_sandbox::sealed_action_has_normalized_uid_gid_and_groups` |
| Synthetic `/etc/passwd` and `/etc/group` describe the normalized account | `linux_sandbox::sealed_action_gets_synthetic_account_files` |
| Synthetic account files never leave read-only dirs in reusable sandboxes | `linux_sandbox::account_files_never_leave_read_only_directories_in_reusable_sandboxes` |
| `/dev/shm` is private and writable | `linux_sandbox::sealed_action_gets_private_writable_dev_shm` |
| `/dev/pts` is private inside the device tree | `linux_sandbox::sealed_action_gets_a_private_dev_pts_mount` |
| Declared inputs are read-only and cannot corrupt the CAS | `linux_sandbox::declared_inputs_are_read_only_and_do_not_corrupt_the_cas` |
| Writable inputs are private copies and cannot corrupt the CAS | `linux_sandbox::writable_inputs_are_private_copies_and_do_not_corrupt_the_cas` |
| Declared toolchain roots are visible but read-only | `linux_sandbox::declared_toolchain_roots_are_visible_but_read_only` |
| No implicit standard host mounts are provided | `linux_sandbox::declared_toolchain_actions_do_not_get_standard_host_mounts` |
| Known non-hermetic kernel/device/time surfaces remain visible | `linux_sandbox::documented_non_hermetic_kernel_and_device_surfaces_are_visible` |
| Known non-hermetic `/proc` mount/cgroup surfaces remain visible | `linux_sandbox::documented_proc_mount_and_cgroup_surfaces_are_visible` |
| Provenance floor fails closed on weak platforms & queries | `provenance::enforcement_floor_fails_closed_on_weak_platforms`, `provenance::enforcement_floor_applies_to_queries_too` |

| Guarantee or documented surface | macOS test (`crates/anneal-exec/tests/`) |
|---|---|
| Undeclared host files cannot be read | `macos_sandbox::sealed_action_cannot_read_undeclared_host_file` |
| Undeclared host paths cannot be written | `macos_sandbox::sealed_action_cannot_write_undeclared_host_file` |
| Symlinks cannot escape to denied host paths | `macos_sandbox::sealed_action_cannot_escape_through_symlink_to_undeclared_host_file` |
| Denied host paths may still be visible as metadata | `macos_sandbox::sealed_action_reports_undeclared_host_metadata_as_visible` |
| Declared inputs and outputs work under the Seatbelt profile | `macos_sandbox::sealed_action_can_read_declared_input_and_write_declared_output` |
| Declared toolchain roots are readable but not writable | `macos_sandbox::declared_toolchain_root_is_readable_but_not_writable` |
| Private home and temp paths are writable | `macos_sandbox::sealed_action_gets_private_writable_home_and_tmp` |
| Network is denied by default | `macos_sandbox::sealed_action_cannot_connect_to_host_loopback_by_default` |
| Unix sockets work only in the action's private directories | `macos_sandbox::unix_sockets_work_only_in_private_directories` |
| Tests get a short private `TMPDIR` that is removed | `macos_sandbox::tests_get_a_short_private_tmpdir_that_is_removed` |
| `HostLoopback` reaches localhost and nothing external | `macos_sandbox::host_loopback_allows_localhost_and_nothing_external` |
| Fixed-output/network-capable actions can reach host loopback | `macos_sandbox::fixed_output_action_with_network_capability_can_reach_host_loopback` |
| Parent file descriptors are not inherited | `sandbox_fds::sealed_action_does_not_inherit_parent_file_descriptors` |
| Parent stdin is not inherited | `sandbox_fds::sealed_action_gets_null_stdin_instead_of_parent_stdin` |
| Provenance floor fails closed on weak platforms & queries | `provenance::enforcement_floor_fails_closed_on_weak_platforms`, `provenance::enforcement_floor_applies_to_queries_too` |
