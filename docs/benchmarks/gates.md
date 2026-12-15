# Agent benchmark gates

[`scripts/check-agents.py`](../../scripts/check-agents.py) is a stdlib-only checker for
JSONL telemetry produced by [`scripts/bench-agents.py`](../../scripts/bench-agents.py).
It validates benchmark invariants without hard-coding machine-specific wall times and
optionally enforces relative wall-time and memory regression bounds against a matching
baseline run.

## What it checks

1. **Record integrity**: every non-blank line must be a valid JSON object with finite,
   non-negative metrics, a non-empty list of unique agents, consistent
   `first_s` / `median_s` / `last_s` summary statistics, and no duplicate `(tool, phase)`
   records across the input files. Valid `read_*` records emitted by `--read-probe` are
   validated and excluded from batch phase comparisons.
2. **Phase and agent coverage**: every checked tool must include all required phases
   (default: `fresh,noop,edit,test`), and every checked `(tool, phase)` record must have
   the exact same set of agents (and match `--agents N` when provided).
3. **No unexpected `noop` executions**: for every Anneal configuration
   (`tool != "cargo"`), every agent in the `noop` phase must report `executed == 0`.
4. **Shared compiler cache reuse on fresh builds**: for every Anneal `fresh` batch with
   more than one agent (`len(jobs) > 1`), total compiler `hits` across agents must be
   greater than zero. Single-agent fresh runs start from an empty store and are exempt.
5. **Optional relative regression bounds** (with `--baseline`): every checked candidate
   `(tool, phase)` must exist in the baseline with the exact same set of agents. When
   configured, relative increases in `wall_s` (`--max-wall-regression-pct`) and memory
   (`--max-memory-regression-pct`, defaulting to `peak_anon_mib`) must stay within the
   requested percentage over baseline.

Exit codes: `0` on pass, `1` on validation or regression failure, `2` on invalid CLI
arguments.

## Usage

### Validate a combined or split run

Validate a combined JSONL log (such as the saved measurements in
[HDD](agents-hdd.jsonl) or [NVMe](agents-nvme.jsonl)):

```sh
python3 scripts/check-agents.py docs/benchmarks/agents-nvme.jsonl
```

Or pass multiple per-mode files from one [`bench-agents.py`](../../scripts/bench-agents.py)
loop directly:

```sh
python3 scripts/check-agents.py --agents 10 \
  agents-cargo.jsonl agents-4.jsonl agents-4-declared.jsonl
```

### Compare against a matching baseline

Compare candidate file(s) against one or more `--baseline` files (the `--baseline` flag
is repeatable):

```sh
python3 scripts/check-agents.py \
  --baseline docs/benchmarks/agents-hdd.jsonl \
  --max-wall-regression-pct 15 \
  --max-memory-regression-pct 30 \
  docs/benchmarks/agents-nvme.jsonl
```

If a CI job only benchmarks a subset of modes (for example `4`), it can still compare
against a multi-mode baseline file; extra baseline tools are reported as unchecked rather
than treated as failures. Pass `--tools` to require specific modes in the candidate:

```sh
python3 scripts/check-agents.py \
  --baseline baseline-nvme.jsonl \
  --tools 4 \
  --max-wall-regression-pct 15 \
  --max-memory-regression-pct 15 \
  agents-4.jsonl
```

## Choosing CI bounds

- **Match host, filesystem, and agent count**: relative bounds only make sense when
  candidate and baseline come from the same runner class, storage/filesystem, and
  `--agents` count. The saved [HDD](agents-hdd.jsonl) and [NVMe](agents-nvme.jsonl)
  logs differ in storage media, filesystem, and scheduling priority (see
  [agents.md](agents.md#workload)).
- **Prefer `peak_anon_mib` for memory gates**: `--memory-metric` defaults to
  `peak_anon_mib` because `peak_total_mib` (`memory.peak`) includes charged kernel page
  cache and shifts substantially across filesystems (for example ZFS ARC outside the
  cgroup versus ext4 page cache inside it). Pass `--memory-metric peak_total_mib` only
  when comparing identical filesystem setups and intentionally tracking page-cache peaks.
- **Watch relative jitter on `noop`**: `noop` runs take roughly 0.1 s, so a 10 ms
  scheduling blip reads as a +10% wall-time delta. In CI, run the full four-phase
  invariant check (`fresh,noop,edit,test`) first, and if you want tighter relative
  wall-time bounds, scope the timed gate with `--phases fresh,edit,test`.
- **No fixed timing constants**: keep gates relative to a recorded baseline rather than
  hard-coding absolute second thresholds that break across runner hardware.

## Tests

Run the lightweight unit test suite (stdlib `unittest`, covers the saved
`agents-{hdd,nvme}.jsonl` logs, coverage, invariants, regression edge cases, and
malformed records):

```sh
python3 -m unittest scripts/test_check_agents.py
```
