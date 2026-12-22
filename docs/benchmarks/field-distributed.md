# Field-distributed remote cache (separate Linux containers)

`scripts/field-distributed/field_distributed.py` deploys the real
`anneal cache serve` and real `anneal build` clients into **11 separate
disposable Linux containers** joined by a Docker **internal** bridge network.
Every role has its own network, mount, PID, UTS and IPC namespaces, its own
private tmpfs `--store-dir local` store, and only the secrets that role
needs. It then runs CI-to-developer, developer-to-developer, concurrent
fan-out, authentication, reachability, namespace, signed-validation and
tampering scenarios. Every consumer output is checked against a
network-less oracle container and against bytes computed independently.

This builds on the loopback gate in [wave-remote.md](wave-remote.md). That
gate runs all roles as processes on `127.0.0.1` in a single namespace. Here
the traffic crosses real veth pairs and a Linux bridge, resolves the server
by DNS name (`http://cache:8080`), and passes through separate kernel network
stacks.

> **Single physical host limit.** All 11 containers run inside one Docker
> Desktop Linux VM (linuxkit 7.0.14, aarch64) on one Mac. The bridge is
> virtual. It adds no WAN latency, has no bandwidth limit, and has no packet
> loss, TLS, proxies or NAT. The containers share one kernel, one page cache
> and one CPU and disk pool, so the fan-out consumers compete for the same
> cores as the server. No second linked machine was available. See
> [True multi-host deployment](#true-multi-host-deployment) for how to run
> the same roles on separate machines.

## Topology

| Container | Network | Privileges | Holds | Purpose |
| --- | --- | --- | --- | --- |
| `cache` | `net` (alias `cache`) | unprivileged, `--read-only` rootfs, `--cap-drop ALL`, `no-new-privileges` | bearer token | `anneal cache serve --bind 0.0.0.0:8080 --max-bytes 192M`, tmpfs store |
| `oracle` | **none** | privileged (sandbox) | nothing | clean local builds of v0 and v1 |
| `ci` | `net` | privileged | token, HMAC **signing** key | CI producer (rw), signed validated publish |
| `dev1` | `net` | privileged | token | consumer (ro), then editor and publisher (rw) |
| `dev2` | `net` | privileged | token, verify keys | second developer (rw consumer), namespace and empty-token controls |
| `fan1..3` | `net` | privileged | token, verify keys | concurrent read-only consumers, validation consumers, tamper consumer |
| `intruder` | `net` | privileged | **wrong** token only | authentication negative control |
| `rogue` | `net` | privileged | token, **no** signing key | unsigned producer (validation negative control) |
| `offnet` | `net-off` (second internal bridge) | privileged | correct token | reachability control: the server is not on its network |

The client containers are privileged only so that anneal's enforced Linux
sandbox (user, mount and network namespaces) can run. Without it, results
are not `Promotable` and nothing is published (see wave-remote.md). The
cache server needs no privileges.

### Isolation and safety invariants

The gate checks each of these on every run.

- Both networks are `--internal` bridges. No container has a default route, so no external address can be reached. This was verified from `/proc/net/route` without sending any external traffic.
- No container publishes any port. The gate checks `PortBindings`/`Ports` from `docker inspect`.
- The net, mnt, pid and uts namespace IDs are pairwise distinct across all 11 containers. The oracle has no ethernet interface.
- Secrets are generated per run on the host. They reach a container only through `docker exec -i` stdin, into a `0600` file on a 1 MiB `noexec` tmpfs at `/run/fd`. They never appear on argv, in container env or labels, or on disk on the host. The server reads its token from that file into its environment. The evidence is scrubbed of every secret value, the repo path and the run ID, and the scrub is asserted afterwards.
- The shared resources are mounted read-only: `anneal-linux-sandbox-target` (`/target/wave/final/anneal` and its sibling `anneal-rustc-wrapper`), `anneal-linux-sandbox-nix`, `scripts/field-distributed` and `scripts/bench-remote`. The image `anneal-linux-sandbox-test` is used as is, with no build or tag. Every container and network is named `anneal-fd-<run>-*` and labelled `anneal.field-distributed=<run>`. Teardown runs in `finally` and the gate requires 0 leftovers. `field_distributed.py cleanup` removes only resources with that label.
- The run aborts above a **1 GiB** budget. The budget covers all container tmpfs stores, the server store and the host scratch (`target/field/distributed`). The measured peak was **430 MB**, about 410 MiB.

Toolchain: `anneal build` requires `ANNEAL_TOOLCHAIN_MANIFEST`. The harness
does not run `nix develop`, which could fetch from the network. It selects a
manifest from the read-only Nix volume that already provides the
`posix-runtime` tools `sh`, `cat`, `cp` and `mkdir`, and records its name and
SHA-256. Set `FD_MANIFEST=/nix/store/...json` to pin one.

## Scenarios and exact assertions

The workload is the wave-remote `full` profile: 16 genrules, each producing a
file artifact and a tree artifact, plus a `bundle` that embeds every tree
member. That is N+1 = 17 actions and about 25.7 MB of outputs per build.

| Scenario | Containers | Assertion |
| --- | --- | --- |
| oracle | `oracle` (no network) | v0 and v1 each execute 17. Bytes match the independent expectation. |
| CI → developer | `ci` rw → `dev1` ro | CI executes 17 and uploads 17. `dev1` executes 0, gets 17 remote hits, uploads 0 and downloads more than 0 bytes. Server object counts are identical before and after the ro consumer. A local rerun gives 17 local hits. |
| concurrent fan-out | `fan1..3` ro, in parallel | Each executes 0, gets 17 remote hits and uploads 0. Bytes match the oracle. |
| developer → developer | `dev1` edits target 0 and publishes; `dev2` consumes v1 | The publisher executes exactly 2 (gen_0 and bundle), gets 15 local hits and uploads 2. `dev2` executes 0 and gets 17 remote hits. |
| wrong token | `intruder` | 17 lookup errors, 0 bytes down, 17 executed, correct bytes |
| empty token | `dev2` | Same as wrong token |
| unreachable | `offnet` | Same as wrong token. DNS and route failure falls back to local execution. |
| namespace separation | `dev2` with `--remote-cache-namespace other-team` | 17 misses, 0 errors, 0 hits and 17 executed, although the default namespace is populated |
| signed import (positive) | `ci` signs (`reproducibility check` + hermetic validated publish into ns `validation`) → `fan1` with trusted key | 1 validation imported and 1 remote hit. The local rerun gives 1 validated local hit. |
| signed import (negatives) | `fan2` wrong key, `fan3` import disabled, `rogue` unsigned publish → `dev2` | 0 imports and 0 hits for each. Each must actually download the record (bytes > 0), so an empty namespace cannot pass. The rogue publish must upload evidence. |
| tamper | `cache` overwrites every stored copy of `art_0.bin` with same-length garbage → fresh `fan1` workspace | Not accepted: 1 executed and 16 remote hits. The server's SHA-256 check purges the blob, the client re-executes gen_0, and the bytes still match the oracle. |
| HTTP auth and latency | `dev1` → `cache` over the bridge; inside `cache` to `127.0.0.1` | 40 × authenticated GET + HEAD of a 64 KiB blob with fresh connections, verifying every response. No token, a wrong token and an unauthenticated PUT each return 401 and leak nothing. |

Each consumer check compares the SHA-256 of every stored file artifact
against the bytes computed in Python from the sources, and against the clean
oracle. It also compares every `anneal outputs` file and tree digest with the
oracle, and the `--out` export of `bundle.txt`. The checks read stored blobs
before the export, so a bad hit cannot be repaired silently.

## Results: Linux arm64, 3 full runs, all PASS

The binary was `/target/wave/final/anneal`, with SHA-256 `5d53b8622de5…`. It
is recorded in the evidence along with the image ID and the manifest hash.
Each full deployment, including bring-up, 27 build steps, the probes and
teardown, took 31–34 s. The [primary evidence](field-distributed.json) is run
1. The [per-run digests](field-distributed.jsonl) cover all three runs.

| Step (container) | Wall ms (runs 1/2/3) | Executed | Remote hits | Down bytes | Up bytes | Requests |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| clean oracle v0 (`oracle`) | 450 / 399 / 297 | 17 | 0 | – | – | 0 |
| CI publish (`ci`) | 488 / 595 / 643 | 17 | 0 | 0 | 26,483,756 | 84 |
| fresh developer (`dev1`) | 100 / 86 / 90 | 0 | 17 | 25,697,324 | 0 | 50 |
| local repeat (`dev1`) | 27 / 34 / 38 | 0 | 0 (17 local) | – | – | 0 |
| fan-out × 3 concurrent (`fan1..3`) | 74–101 each; 0.37–0.41 s for the batch | 0 | 17 each | 25,697,324 each | 0 | 50 each |
| edit and publish (`dev1`) | 248 / 297 / 294 | 2 | 0 (15 local) | 0 | 17,597,841 | 8 |
| second developer (`dev2`) | 84 / 62 / 112 | 0 | 17 | 25,697,324 | 0 | 50 |
| wrong token (`intruder`) | 368 / 372 / 387 | 17 | 0 | 0 | 0 | 17 |
| unreachable (`offnet`) | 435 / 451 / 360 | 17 | 0 | 0 | 0 | 17 |
| other namespace (`dev2`) | 334 / 390 / 426 | 17 | 0 | 0 | 0 | 17 |
| trusted signed import (`fan1`) | 12 / 13 / 29 | 0 | 1 | 541,655 | 0 | 3 |
| tampered blob (`fan1`) | 114 / 106 / 127 | 1 | 16 | 25,156,652 | 0 | 49 |

Bytes and request counts were identical in all three runs. A fresh remote
consumer took 62–112 ms against 297–450 ms for a clean local build, about 4–5×
faster. A local repeat took 27–38 ms.

HTTP request latency used a 64 KiB blob, with fresh connections and 40
samples each, in milliseconds:

| Path | GET median (runs 1/2/3) | GET p90 | HEAD median |
| --- | --- | --- | --- |
| bridge (`dev1` → `cache`) | 1.49 / 0.64 / 1.19 | 3.45 / 0.95 / 4.62 | 1.68 / 0.59 / 1.40 |
| loopback (inside `cache`) | 1.04 / 0.60 / 1.02 | 2.40 / 1.02 / 3.87 | 0.85 / 0.54 / 0.78 |

The virtual bridge adds about 0.05–0.45 ms per request over loopback in the
same VM. The variation between runs is larger than the gap between the two
paths, because all containers share the CPUs of one VM. Treat these figures
as a lower bound for any real network.

The server finished each run with 62 blob, 41 action and 2 evidence objects
(45.8 MB). The tamper control found and corrupted 3 stored copies of
`art_0.bin`, in the default namespace and in the two validation namespaces.

## Commands

```sh
# offline tests: gate, sanitizer, docker argv, agent helpers (no Docker or network)
python3 -I -B scripts/field-distributed/test_field_distributed.py

# offline replay: re-gate the recorded evidence; the verdict must equal the recorded one
python3 -B scripts/field-distributed/field_distributed.py replay docs/benchmarks/field-distributed.json

# live deployment (~35 s). Needs Docker, the anneal-linux-sandbox-test image and
# the anneal-linux-sandbox-target / -nix volumes
# Populate the Linux volume on a new machine.
ANNEAL_LINUX_NIX=1 ANNEAL_LINUX_SANDBOX_COMMAND="cargo build --locked --release -p anneal-cli -p anneal-rustc-wrapper" ./scripts/test-linux-sandbox-docker.sh
python3 -B scripts/field-distributed/field_distributed.py run --profile full \
  --json-out docs/benchmarks/field-distributed.json
python3 -B scripts/field-distributed/field_distributed.py run --profile smoke   # 4 targets

# summarize several evidence files into JSONL
python3 -B scripts/field-distributed/field_distributed.py digest run1.json run2.json > field-distributed.jsonl

# remove leftovers from an interrupted run (label-scoped)
python3 -B scripts/field-distributed/field_distributed.py cleanup
```

Exit codes: 0 means the gate passed, 1 means a correctness or expectation
failure (listed as `FAIL …`), and 2 means an environment error (missing
image or volume, unhealthy server, or budget exceeded). `--keep` keeps
`target/field/distributed/{evidence.json,server.log}`, both sanitized.

## True multi-host deployment

To remove the single-host limit, run each role on its own machine. Linux
x86_64 or arm64 with unprivileged user namespaces is required for any
producer, because only enforced-sandbox results are promoted. The same
`agent.py` drives each role, and the gate re-evaluates the collected steps
with `"deployment": "multi-host"`. In that mode, the Docker-specific topology
checks are replaced by a check that at least 3 distinct hosts took part.

1. **Network.** Put the hosts on a private network: a VPC subnet, a
   WireGuard mesh or a lab VLAN. On the cache host, allow inbound TCP 8080
   (or 443) only from the CI and developer addresses. The server speaks
   plain HTTP with bearer auth, so off a trusted private link, terminate TLS
   in front of it with a reverse proxy holding an internal-CA certificate.
   Clients then use `https://cache.internal`.
2. **Cache host (A).**
   ```sh
   install -m 0600 /dev/stdin /etc/anneal/cache-token   # paste the token from your secret manager
   ANNEAL_CACHE_SERVER_TOKEN="$(cat /etc/anneal/cache-token)" \
     anneal cache serve --bind 10.0.0.10:8080 --dir /var/lib/anneal-cache --max-bytes 50G
   ```
   Do not pass `--bearer-token` on the command line, because argv is visible
   in `ps`.
3. **CI producer (B).** Store the token and the HMAC signing key (`id:hex`)
   in the CI secret store and write them to 0600 files at job start. Then
   run `anneal build //... --remote-cache https://cache.internal
   --remote-cache-namespace <repo>` with `ANNEAL_REMOTE_CACHE_TOKEN` and
   `ANNEAL_REMOTE_SIGNING_KEY_FILE` set. For signed validation, add
   `--exec-mode hermetic --remote-assurance validated --local-assurance
   validated` and run `anneal reproducibility check` first.
4. **Developers (C, D).** Use the same URL and namespace with
   `--remote-cache-read-only`, plus `ANNEAL_REMOTE_VERIFY_KEY_FILE` and
   `ANNEAL_REMOTE_TRUST_VALIDATION=1`. Distribute only the verify key, never
   the signing key. A developer who publishes edits drops
   `--remote-cache-read-only`.
5. **Reproduce this gate across hosts.** Copy `scripts/field-distributed`
   and `scripts/bench-remote` to every host. Install the secrets with
   `python3 agent.py put-secret token < tokenfile` (and `sign`, `verify`,
   `verify-wrong`). Run the steps from `Field.scenarios()` in the same order
   on the matching host, for example:
   ```sh
   python3 -I -B agent.py build '{"scenario":"ci_to_dev","role":"ci-producer","workspace":"ci","profile":"full",
     "anneal":"/usr/local/bin/anneal","url":"https://cache.internal","remote":"rw","token_secret":"token"}'
   ```
   Collect each JSON line into `steps`, and `agent.py identity` per host into
   `identities`. Run `agent.py probe` from a developer host (`bridge`) and on
   the cache host (`loopback`), and `agent.py tamper /var/lib/anneal-cache
   <digest>` last, on a disposable cache directory only. Then write
   `{"schema": "anneal-field-distributed-v1", "deployment": "multi-host",
   "profile": "full", ...}` and run `field_distributed.py replay` on it.
   Without root, set `FD_BENCH_DIR` and change `SECRETS`/`WORK` in
   `agent.py` to writable locations.
6. **Add real-network measurements.** Run consumers from different
   sites or regions, and repeat each step at least 5 times. To emulate
   network conditions, use `tc qdisc add dev eth0 root netem delay 30ms
   rate 100mbit` on a developer host. The image used here has no `tc`.
   Record the RTT measured by `agent.py probe` next to each build time.

## Not covered

- Real WAN conditions: RTT, bandwidth and loss. TLS termination, HTTP proxies, and client and server on different kernels or CPU architectures.
- Server restart, persistence across restarts, and eviction under `--max-bytes` pressure. The store holds 46 MB against a 192 MB budget.
- A large number of concurrent clients. Fan-out is 3 here (configurable 2–6).
- Long-lived key rotation and revocation of signing keys.

## Integration replay

The [Linux debug candidate](field.zip "ZIP member field-distributed-candidate.json") passed the same
full topology and controls. The teardown check counted zero remaining networks
and containers. The original three runs supply the performance observations.
