# Graduated Survey Adoption & Native Parity Harness (`scripts/outcome-adoption`)

CI-usable validation, inventory, and Anneal-vs-native parity harness for the **`graduates`** cohort of digest-pinned survey repositories (`scripts/fixtures/corpus/graduates/`).

## Design Principles

- **Zero pin duplication:** Every graduated repository reuses its exact 40-hex commit + 64-hex SHA-256 `github_repository(...)` target (`//:survey_<id>`) from `scripts/fixtures/corpus/survey/sources/BUILD.anneal`.
- **Disjoint from existing 32 integrations:** Offline validation rejects any overlap with `scripts/fixtures/corpus/catalog.toml` (10 `core`) or `scripts/fixtures/corpus/wave/catalog.toml` (22 `wave`).
- **Reviewed safe native execution:** Native parity commands are strictly allowlisted explicit `argv` lists (shell wrappers `sh`/`bash` are forbidden), run with redirected `HOME`/stores/caches inside disposable per-repo scratch, use `--ignore-scripts` / `--no-build` / `--locked --offline`, preserve `.venv/bin/python` symlinks without dereferencing to Nix store interpreters, and execute inside macOS Seatbelt (`sandbox-exec`, network-denied, write-restricted to scratch, host credentials denied) when available.
- **Bounded serial scratch with process-group teardown:** One project runs at a time under `--scratch-dir` (default `target/outcomes/adoption/work`) with a live sampling watchdog enforcing `--max-scratch-mib` (default `750`; use `2048` on Linux CI where ELF debug artifacts are larger). Subprocesses run in isolated sessions (`start_new_session=True`) so timeout or budget overage terminates the entire process group (`os.killpg`) and waits for descendants to exit before retryable cleanup (`force_rmtree`).
- **Sanitized reproducible artifacts:** JSONL logs scrub host home directories, `<repo>`, `<scratch>`, `<tmp>`, and `/nix/store/<hash>-...` prefixes, and record SHA-256 digests of the Anneal binary, sibling `anneal-rustc-wrapper`, active `ANNEAL_TOOLCHAIN_MANIFEST`, and all fixture files.

## CLI Reference

```sh
# 1. Offline validation & unit tests (no network, no Anneal binary required)
nix develop --command python3 -B -m unittest discover -s scripts/outcome-adoption -p 'test_*.py' -v
nix develop --command python3 -B scripts/outcome-adoption/run.py validate --check-inventory
nix develop --command python3 -B scripts/outcome-adoption/run.py list
nix develop --command python3 -B scripts/outcome-adoption/run.py inventory --check
nix develop --command python3 -B scripts/outcome-adoption/run.py run --dry-run

# 2. Run a subset or shard in CI (reuses prebuilt anneal + sibling wrapper)
nix develop --command python3 -B scripts/outcome-adoption/run.py run \
  --anneal target/debug/anneal \
  --only dialoguer,pluggy \
  --scratch-dir target/outcomes/adoption/work \
  --max-scratch-mib 750 \
  --jsonl target/outcomes/adoption/sample.jsonl

# 3. Managed Anneal-only replay (e.g., Linux CI without native parity)
nix develop --command python3 -B scripts/outcome-adoption/run.py run \
  --anneal target/debug/anneal \
  --skip-native \
  --max-scratch-mib 2048 \
  --scratch-dir target/outcomes/adoption/work \
  --jsonl target/outcomes/adoption/linux-graduates.jsonl

# 4. Run the full cohort serially with native parity (resumable on interruption)
nix develop --command python3 -B scripts/outcome-adoption/run.py run \
  --anneal target/debug/anneal \
  --scratch-dir target/outcomes/adoption/work \
  --max-scratch-mib 750 \
  --timeout 360 \
  --jobs 1 \
  --debug-info none \
  --resume-jsonl \
  --jsonl target/outcomes/adoption/macos-graduates.jsonl

# 5. Render a Markdown summary table from a recorded JSONL run
nix develop --command python3 -B scripts/outcome-adoption/run.py report \
  docs/benchmarks/outcome-adoption.jsonl
```

## Outputs & Integration

- Catalog & scenarios: `scripts/fixtures/corpus/graduates/`
- Reviewed inventory: `docs/benchmarks/outcome-adoption-inventory.json`
- Sanitized trial log: `docs/benchmarks/outcome-adoption.jsonl`
- Benchmark report, limits & scheduled checks: `docs/benchmarks/outcome-adoption.md`
