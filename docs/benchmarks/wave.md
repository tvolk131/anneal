# Build performance and reliability

These experiments use a frozen pre-change release and several measured candidate builds. Each linked report identifies its workloads and platform. The macOS arm64 host was busy and also hosted the Linux arm64 sandbox container. Compare results within a workload. Runs used different candidate snapshots as changes landed, and fixes made after measurement are called out in the reports.

| Workstream | Evidence | Remaining limitation |
|---|---|---|
| [Rust edits](wave-rust.md) | The 96-crate macOS release trial reduced checkpoint and cleanup from 1.43 s to 0.37 s for a leaf edit and 5.95 s to 1.19 s for a 42-crate fanout. | More CPU was used. End-to-end times still exceeded 1.5× native Cargo. On Linux without cloning, fanout edits were slower. |
| [Scheduling](wave-scheduling.md) | All 80 contention rounds across both platforms produced the intended bytes and execution counts. The shared cold action ran once per round. | The macOS fairness workload was flat and some tail latencies rose. A producer waiting over ten seconds can still cause duplicate work. |
| [Planning and audit](wave-analysis.md) | All 20 normalized discovery results and 15 incremental results matched. Ordinary clean and dirty plans on two small workspaces took 27–39 ms. | Larger audits, base comparisons and cached verification exceeded 50 ms. The 1,000-file freshness slowdown varied across replays. |
| [Verification costs](wave-storage.md) | Tree checks used 5–13% less CPU on Linux. A single inventory pass cut synthetic GC time by 11% on macOS and 7% on Linux. | Verified hit latency varied across runs. Tree CPU gains were smaller on macOS. |
| [Upstream projects](wave-corpus.md) | All 22 additional upstream projects passed on baseline and candidate builds. Each detected its injected fault and matched clean and warm results. The total inventory is 32. | Each trial covers the declared scenario and fault. An observed match grants no rule-level trust. |
| [Authenticated cache](wave-remote.md) | Both independent Linux consumers reused 17/17 actions. One signed validation imported. Wrong-key, disabled and unsigned controls imported zero. | Loopback only. macOS exercised local fallback under best-effort isolation. |
| [Interruption and retention](wave-soak.md) | Six first-rebuild failures in 26 baseline hard kills led to a writer lock. The release candidate recovered after all 20 hard kills and 12 graceful termination signals that landed. | macOS Cargo library bytes can still differ across workspaces. The soak exercises sequential workspace churn. |
| [First verification](wave-adoption.md) | Three of three fresh projects verified without editing generated build definitions, up from one of three. | The harness provided prerequisites and reconciled a mismatched package-manager pin. It does not measure human setup time. |

## Priorities for the next measurements

1. Isolate the variable macOS freshness cost. Separate Git inventory, file hashing, process startup and receipt serialization. Retain the independent pre-build and post-build checks.
2. Measure compiler and sandbox launch costs on the Rust edit path alongside checkpoint CPU. Test Linux on a clone-capable filesystem and keep the ordinary incremental case as a separate control.
3. Repeat shared scheduling and authenticated cache measurements on isolated machines. Include a real network and longer cold producers before estimating fleet capacity.

The CI smoke tests cover the authenticated cache and interruption recovery on macOS and Linux. Large timings are observations and have no fixed CI latency thresholds.
