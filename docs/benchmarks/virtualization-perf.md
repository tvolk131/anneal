# Read-only tree staging and sandbox reclamation benchmark

[`scripts/virtualization-perf/run.py`](../../scripts/virtualization-perf/run.py) runs a paired, end-to-end comparison of two release CLIs. It stages an immutable tree input into a sealed consumer and reclaims the sandbox afterward, at 2,000 and 20,000 files.

## Integrated release measurement

The [records](history.zip "ZIP member virtualization-trees.jsonl") and [summary](history.zip "ZIP member virtualization-trees.json")
cover three alternating pairs after one warm-up on macOS arm64. Each row
shows median milliseconds. Wall time includes waiting for cleanup at process
exit. Native copy uses per-file clones and includes deletion.

| Files | Read | CLI before | CLI after | Materialize before | Materialize after | Native read only | Native copy, read and delete |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,000 | 16 files | 1,656 | 434 | 1,300 | 81 | 16 | 758 |
| 2,000 | full hash | 1,827 | 660 | 1,370 | 65 | 131 | 1,023 |
| 20,000 | 16 files | 11,670 | 2,994 | 9,580 | 646 | 20 | 5,910 |
| 20,000 | full hash | 13,679 | 5,367 | 9,150 | 769 | 2,705 | 7,899 |

All twelve paired differences favored the candidate. Every output matched,
the probes saw identical mutation behavior, all store objects checked out,
and no transient entries remained at exit. The candidate's teardown phase
took under 1 ms because it hands deletion to a worker. That worker still
has to finish before exit. For example, staging 20,000 files and reading
just 16 took 2.99 s end to end, of which staging accounted for 0.65 s.

Cold setup at 20,000 files took 18.43 s before and 19.04 s after. Setup
includes producing the tree and building the first template in the candidate.
This was one observation per arm in fixed order. The load average was
452–466 on 14 CPUs. The warm differences are large, but three pairs give
only 75% coverage even for the interval spanning all paired differences.
Use more trials on a quiet host to estimate the size of the effect.

## Invocation

```sh
nix develop "$PWD/target/virtualization/dev-profile" --command \
  python3 -I scripts/virtualization-perf/run.py \
    --baseline target/virtualization/before/anneal \
    --candidate target/virtualization/after/anneal \
    --trials 9 --label final \
    --scratch target/virtualization/perf-run \
    --out-dir target/virtualization/perf-results/final
```

- Point `--candidate` at the integrated build. Both binaries are only executed, never rebuilt.
- The run writes `results.jsonl`, `summary.json` and `summary.md` to `--out-dir`. It exits 1 if any hard check fails.
- Scratch defaults to `target/virtualization/perf-run`. The run refuses to start if that directory exists, aborts if it grows past `--cap-gib` (default 2), and deletes it at exit unless `--keep` is passed.
- Other options are `--sizes 2000,20000`, `--modes few,full`, `--warmup 1`, `--settle-s 2` and `--no-native`.
- `python3 -I scripts/virtualization-perf/test_run.py` checks the fixture, the consumers and the expected outputs natively in under a second, with no Anneal binary.
- With 9 trials, expect about 15 to 20 minutes on a loaded M-series host. Most of that is the 20k size.

## What one run does

1. A deterministic `genrule //:tree` writes N files. Every file lives under `tree/pNN/dN/` with distinct sizes up to 1.7 KB. The tree also holds an executable `bin/tool.sh` and a relative symlink. The producer is cached, so it runs once per arm.
2. Two uncacheable sealed consumers take the tree as a read-only input. `few` runs `cat` on 16 spread-out files. `full` walks the whole tree and hashes every path and every byte with the pinned `python` toolchain. Since neither is cacheable, every `anneal build` stages, runs and reclaims a fresh sandbox.
3. Each arm gets its own workspace, workspace-local store (`ANNEAL_STORE_DIR=local`), `TMPDIR` and XDG directories. Trials alternate the arm order (AB, BA, ...) and the mode order.
4. Wall time runs from spawn until `wait4` reports CLI exit, so in-process reclamation is included. CPU and peak RSS come from the same `wait4`. The `-v` phase timings (`materialize`, `run`, `teardown`) are parsed into each record.
5. Two native controls run every trial. `native_read` runs the same consumer command on a pre-staged plain copy, which gives the read floor. `native_stage` does a clone copy (`cp -cR` on macOS, `cp -R --reflink=auto` on Linux), runs the consumer and then `rm -rf`, which provides a per-file control.

## Checks

Hard failures make the verdict `fail`.

- Every CLI run exits 0 and reports the consumer as executed, not cached.
- Consumer output matches bytes computed independently by the harness. For `few` that is the exact file contents. For `full` it is the file count plus SHA-256 of the sorted path list and of the concatenated content. Native controls are held to the same check.
- Before and after the trials, a `probe` consumer tries to mutate its inputs by append, chmod then append, truncate, create, remove, rename, hardlink then write, and directory chmod. Afterwards every store object must still hash to its name, and a fresh `full` run must see pristine content. The checkout outside `.anneal` must also be byte-identical to its state after setup. The executable bit and the relative symlink must survive staging.
- No entry may remain under `.anneal/local/{sandboxes,queries,tmp}` or as `.retired-*` once the settle window ends.

Soft findings are reported but do not fail the run.

- Transient entries still present at the moment the CLI exits. Their deletion is not in the wall time, so the time until they disappear is recorded as `settle_ms`.
- A nonzero probe exit, or a mutation the two arms treat differently. This flags a changed protection policy for review.

## A/A smoke result

This run used `target/architecture/updated/anneal` (sha256 `e14e27a9e66614fd`) in both arms, because `target/virtualization/before/anneal` was not built yet. It had 3 trials on darwin-arm64 with 14 CPUs, and the load average went from 187 to 400 during the run. All hard checks passed. The numbers only show that the harness works. They are not a performance baseline.

| Files | Mode | Arm A p50 ms | Arm B p50 ms | A/A Δ p50 ms | native read | native stage | materialize p50 ms A / B | teardown p50 ms A / B |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2,000 | few | 1,564 | 2,089 | +279 | 22 | 622 | 1,190 / 1,640 | 170 / 134 |
| 2,000 | full | 2,155 | 1,893 | −262 | 158 | 996 | 1,660 / 1,380 | 156 / 165 |
| 20,000 | few | 12,516 | 13,735 | +1,589 | 23 | 6,578 | 10,370 / 11,030 | 1,230 / 1,350 |
| 20,000 | full | 22,618 | 17,454 | −1,535 | 1,518 | 8,634 | 18,590 / 13,070 | 1,220 / 1,370 |

- Production staging dominates. `few` reads 16 files but still pays about 0.5 ms per staged file under this load, and teardown adds roughly another tenth. The `few` minus `native_read` gap is the staging plus reclamation cost a virtualized tree could remove.
- No run left transient entries at CLI exit, and the store and checkout stayed intact.
- In the current macOS policy, plain append and truncate of an input are denied. Chmod then append, create, remove, rename and hardlink then write are allowed inside the sandbox, because each staged file is a private clone. None of them reached the store.
- Peak scratch was 237 MiB at 20k files, and the scratch directory was removed at the end.

## Caveats

- The consumer is a `genrule`, whose produced tree arrives as a routed data input (`mirror_to_tree`). On macOS this takes the same staging path as dependency trees, including eligible template clones. On Linux, `mount_tree` bind-mounts only non-mirrored sealed trees, so this fixture measures Linux per-file staging and not the read-only bind mount.
- Under the dev shell, `ANNEAL_TOOLCHAIN_MANIFEST` is kept and the sandbox sees only pinned tools. Outside it the harness sets `ANNEAL_HOST_TOOLCHAINS=1`. The `full` and probe consumers include about 30 ms of Python startup in both arms.
- The A/A spread reached ±30% at load averages of 200 to 400. For tighter estimates use a quiet host and at least 9 trials. Check `load1` in each record, and treat the order-statistic CI as indicative below 10 trials.
- Leftover tracking only sees the transient roots listed above. It would miss a detached reclaimer working elsewhere or a surviving child process.
- macOS `wait4` CPU can undercount descendants. `--out` export of the one-file result adds a small constant cost to both arms.
- `native_stage` clones a plain directory and skips CAS verification, so its costs differ from those of a sealed action.
- Setup always builds the baseline producer first. Cold setup times are recorded but not paired.
