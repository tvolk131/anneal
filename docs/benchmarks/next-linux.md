# Linux upstream acceptance

A single Linux arm64 replay passed all 32 reviewed upstream scenarios.
The suites reported 5,272 baseline cases, including 55 skips. All 32
injected faults produced failing cases. After recovery each warm run
agreed with a clean run. The 22 wave scenarios also exercised a benign
edit with seed `20261216`. The [records](next-linux.jsonl) include the
compiler wrapper, CLI, toolchain and fixture hashes, per-project Git and
archive pins, verdicts and case counts. The manifest filename is normalized.

This was a debug build in the repository's Linux sandbox container with the
Nix toolchains. The host was busy with concurrent work. Use the verdicts and
case counts for regression testing. The timings are unsuitable for comparing
machines or estimating speedups.

## Additional verification checks

A [separate replay](verification.zip "ZIP member next-linux-overlays.json") tested eight changes on seven
upstreams that the original selections missed. Each unmodified project
passed, the added check caught its assigned regression, and the repaired
project passed again. Seven checks run upstream suites or tools. The eighth
adds a focused FastAPI authorization test. Peak scratch use was 479.2 MiB.

## Why eight scenarios initially failed

The initial replay passed 24 scenarios. Four exceeded the 1,536 MiB
per-project limit on logical scratch size. Linux debug artifacts and private
copies are both counted. The scheduled profile now allows 4,096 MiB per
project. Peak sampled logical use on this replay was 3,181 MiB.

- FastAPI, serde-json, semver and itoa completed with the larger limit.
- The ipywidgets Python suite needs the C++ runtime for its pyzmq wheel.
  Python receives the Nix runtime library path from the toolchain manifest.
- Remark uses Node's `child_process.exec`. The Linux sandbox exposes
  `/bin/sh` from the declared POSIX runtime for Nix Node actions.
- Jinja's loader test changes the mtime of one template. Its Linux adoption
  patch gives that file a private writable copy.
- The pinned ripgrep suite reports 1,109 cases on Linux and 1,106 on macOS.
  Its injected fault fails 127 cases on Linux and 128 on macOS. Both platforms
  still require the same named failing actions and representative cases.

The runner derives the two Linux-specific scenarios in scratch. It records
their digests separately and checks them on resume. The original fixtures
remain compatible with the earlier macOS measurements.

## Replay

Use the Linux sandbox environment described in [self-hosting](../self-hosting.md).
Run in a writable source copy with the CLI and compiler wrapper side by side.
The upstream inputs require a network connection on an empty store.

```sh
python3 -B scripts/corpus/run.py --anneal /target/debug/anneal \
  --cohort all --edit-seed 20261216 --keep-going --max-scratch-mib 4096 \
  --scratch-dir /tmp/corpus --jsonl /tmp/linux.jsonl
```

The [corpus profiles](../corpus.md) also cover discovery and graph checks.
The eight additional regression trials use different overlays and are
outside the 32 scenarios counted here. Run them separately in the same
writable checkout.

```sh
python3 -B scripts/next-verification/replay.py --anneal /target/debug/anneal \
  --json-out /tmp/regressions.json --max-scratch-mib 4096
```
