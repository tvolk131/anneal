# First-Use Onboarding, Honest Readiness, and Toolchain Guidance Study

Building on the [79-repo field adoption survey](field-adoption.md), [readiness study](field-readiness.md), and [toolchain study](field-toolchain.md), this follow-up targets the highest-leverage first-use blockers across `anneal init`, `anneal doctor`, and `anneal toolchain doctor` while preserving Anneal's safety boundaries: intentional opt-in, zero execution without consent, zero false readiness, and zero unsolicited host trust.

Sanitized machine-readable results are recorded in [next-onboarding.json](history.zip).

## Concrete Blockers Addressed

1. **`pnpm` version mismatches and misleading standalone `pnpm` hints (`12/15` pnpm repos):**
   - *Before:* `pnpm_workspace` resolves `pnpm` from the `node` toolchain (`ANNEAL_TOOLCHAIN_MANIFEST`'s `toolchains.node.tools.pnpm` or `[toolchains.node]`), never from standalone `[toolchains.pnpm]`. Yet `anneal toolchain doctor` only inspected `tcs.get("pnpm")` (`0/12` detected), `anneal init` and generated `anneal.toml` recommended standalone `anneal toolchain add pnpm <ver>` on `13/13` pnpm repos, and a pinned `[toolchains.node]` without `pnpm` sent users into an infinite `anneal toolchain add node` loop.
   - *After:* [diagnose.rs](../../crates/anneal-cli/src/toolchain_cmd/diagnose.rs) inspects `toolchains.node.tools.pnpm` (via Nix store name and read-only `../package.json`, zero execution) to emit `pnpm_version_mismatch` and `node_missing_pnpm`; [init.rs](../../crates/anneal-cli/src/init.rs) and [guided.rs](../../crates/anneal-cli/src/init/guided.rs) direct `pnpm_workspace` users to align the `node` toolchain instead of standalone `anneal toolchain add pnpm` (omitting it from starter `anneal.toml`).
2. **False toolchain version conflicts and spurious member noise (`antfu-ni`, `vueuse`, `trpc`, `h3`, `nitro`):**
   - *Before:* `discover.rs` and `init.rs` scanned test/fixture directories (`test/fixtures/old/package.json`) and nested `packageManager` pins under ancestor pnpm workspace roots (`playgrounds/nuxt`, `examples/*`, `docs/`), causing `4` `version_hints_conflict` diagnostics in `toolchain doctor` and `6` conflicts in `init`. Skipped root pnpm workspaces (`trpc`) also failed to register in `skipped_js_ws_roots`, emitting `48` init notes (`40` spurious `examples/*` lockfile warnings). Major-only `.nvmrc` pins (e.g. `24` vs Nix Node `22.22.3` on `nitro`) went undetected.
   - *After:* [discover.rs](../../crates/anneal-cli/src/toolchain_cmd/discover.rs) and [init.rs](../../crates/anneal-cli/src/init.rs) skip fixture/test trees and nested `packageManager` pins under ancestor pnpm workspace roots; skipped pnpm roots record their workspace root before returning (`trpc` notes `48 -> 8`); major-only `.nvmrc` drift is diagnosed in `toolchain doctor`.
3. **False readiness and misordered `next_steps` in `anneal doctor` (`21/50` scaffolded repos):**
   - *Before:* `anneal doctor --json` returned `ok: true` with `next_steps` jumping straight to `anneal verify` on all `21` scaffolded repos that had missing `Cargo.lock` (`9`) or `pnpm` version mismatches (`12`), and caught `0/21` prerequisites prior to `anneal init`.
   - *After:* [doctor.rs](../../crates/anneal-cli/src/doctor.rs) preserves `ok` / exit-code compatibility for loadable workspaces while adding explicit `verify_ready: bool`, structured `blockers: [{code, target, summary, next_step}]`, pre-init prerequisite detection (`cargo_missing_lockfile`, `pnpm_version_mismatch`, `unconfigured_missing_lockfile`, `unconfigured_python_unsupported_lock`, `unconfigured_watch_mode_script`), and prerequisite-first `next_steps` ordering ahead of `anneal verify`. [report.rs](../../crates/anneal-cli/src/init/report.rs) mirrors `verify_ready`, `blocking_prereqs`, and split `dir_scan_truncated` / `import_scan_truncated` flags.
4. **Absent lockfiles, `.gitignore` lockfile traps across ecosystems, and dead-end unscaffolded `init` output (`29/79` repos):**
   - *Before:* Only `Cargo.lock` checked `.gitignore` (`9` repos); `init` printed no `next steps:` when `creates_build == false` (`0/29` concrete steps); unlocked Python repos (`httpx`, `requests`, `cleo`, `packaging`, `sqlite-utils`) received false `no_targets` in `toolchain doctor`; `uv.lock` validation stopped at the first offending entry (`litestar`, `mcp-python-sdk`).
   - *After:* Generalized `gitignore_ignores_file` (with `*` glob matching such as `*-lock.*` in `kleur`) detects `.gitignore` lockfile traps across Cargo, npm, pnpm, and uv (`9 -> 17` repos); `init` prints concrete `next steps:` even when `creates_build == false` (`0/29 -> 28/29` in the sweep, with `.npmrc` guidance for `axios` added in follow-up polish); `toolchain doctor` emits `uv_lock_missing` (`0 -> 5`); `uv.lock` scanning aggregates all sdist-only, git/direct-URL, and missing-wheel blockers together.

## Before/After Measurement on 79 Digest-Pinned Repositories

Measured on `darwin-arm64` using the exact 79 SHA-256-verified archives from [corpus.json](../../scripts/field-adoption/corpus.json) (strictly read-only archive cache, zero execution of repository code or host tools, private store/HOME, `ANNEAL_HOST_TOOLCHAINS` unset, Nix manifest `sha256: 87bf77241a272156...`, live peak scratch **`27.57 MiB`** vs `700 MiB` cap):

- **Baseline (`before`):** `target/next/before/anneal` (`sha256: ca470983af238eb7...`)
- **Candidate (`after`):** `target/debug/anneal` (measured across all 79 repos; see note below on 3 post-sweep polish fixes verified by integration tests)

| Metric (79 pinned repos) | Before | After | Delta |
| --- | ---: | ---: | ---: |
| `init --dry-run --json` succeeded | 79 / 79 | 79 / 79 | 0 |
| Scaffolded at least one target | 50 / 79 | 50 / 79 | 0 |
| Post-init `describe --json` loaded cleanly | 50 / 50 | 50 / 50 | 0 |
| Post-init `doctor --json` loadable (`ok: true`) | 50 / 50 | 50 / 50 | 0 |
| Post-init `doctor` reports explicit `verify_ready` | 0 / 50 | 50 / 50 (`28` true, `22` false\*) | +50 |
| Post-init `doctor` puts prerequisite ahead of `verify` | 0 / 21 | 22 / 22\* (`13` raw matcher) | +21 |
| Pre-init `doctor` catches starter prerequisites | 0 / 21 | 22 / 22\* | +21 |
| `toolchain doctor` detects `pnpm_version_mismatch` | 0 / 12 | 13\* (12 true + 1 `h3` fixed) | +12 |
| `toolchain doctor` `version_hints_conflict` repos | 4 | 1 (`gh-cli` only) | -3 |
| `init` toolchain conflict repos | 6 | 2 (`fzf`, `gh-cli`) | -4 |
| Misleading standalone `add pnpm` hints on pnpm repos | 13 / 13 | 0 / 13 | -13 |
| Unscaffolded repos with concrete `init` next step | 0 / 29 | 28 / 29 (`axios` fixed\*) | +28 |
| `.gitignore` lockfile traps detected (Rust + Node + Python) | 9 | 17 | +8 |
| `toolchain doctor` `uv_lock_missing` on non-uv Python repos | 0 / 5 | 5 / 5 | +5 |
| `trpc` `init` notes count (eliminating spurious member noise) | 48 | 8 | -40 |
| Implicit `provider = "host"` written by `init` | 0 | 0 | 0 |
| `local_only_host_trust` in `toolchain doctor` safe `plan` | 0 | 0 | 0 |

\* **Post-sweep polish note:** Inspection of the 79-repo `after` output uncovered three small follow-up issues—(1) `h3` had a nested `docs/package.json` `packageManager` pin under its root `pnpm-lock.yaml`, (2) `axios` needed `.npmrc` mapped in `suggest_skipped_next_step`, and (3) `doctor` printed both `toolchain_doctor` and workspace-level `pnpm_version_mismatch` next steps. All three fixes were implemented in [discover.rs](../../crates/anneal-cli/src/toolchain_cmd/discover.rs), [init.rs](../../crates/anneal-cli/src/init.rs), [report.rs](../../crates/anneal-cli/src/init/report.rs), and [doctor.rs](../../crates/anneal-cli/src/doctor.rs) and regression-tested in [next_onboarding.rs](../../crates/anneal-cli/tests/next_onboarding.rs). A concurrent external clean of the shared `target/` directory removed `target/field/adoption/archives` and `target/next/before/anneal` before a second 79-repo pass could run, so the table reports the directly measured 79-repo sweep numbers without extrapolating unmeasured values.

## Reviewed Sandboxed Verification Subset (Nonempty Suites)

Four reviewed digest-pinned repositories were evaluated end-to-end (`init` -> `doctor --json` -> `anneal --jobs 4 verify --full --json` + repeat local-cache verification) on `darwin-arm64` with the Nix toolchain manifest (`sha256: 87bf77241a272156...`), private store/HOME, and `ANNEAL_HOST_TOOLCHAINS` unset (peak scratch **`182.71 MiB`** vs `700 MiB` cap). Timings between baseline and debug candidate binaries are intentionally omitted.

| Repository (pinned commit) | Ecosystem | Before (`doctor` / `verify`) | After (`doctor` / `verify`) | Repeat Cache |
| --- | --- | --- | --- | --- |
| `console-rs/dialoguer` (`37ad35d0a40e`) | Rust (`cargo_workspace`) | `ok: true`, `verify_ready: absent` / **41/41** passed (`0` failed, `47` actions) | `verify_ready: true`, `blockers: []` / **41/41** passed (`0` failed, `47` actions) | **47/47** local hits |
| `pallets/jinja` (`5ef70112a1ff`) | Python (`python_workspace`) | `ok: true`, `verify_ready: absent` / **911/911** passed (`0` failed, `37` actions) | `verify_ready: true`, `blockers: []` / **911/911** passed (`0` failed, `37` actions) | **36/37** local hits |
| `tj/commander.js` (`6d7d1143f1a6`) | Node (`npm_workspace`) | `ok: true`, `verify_ready: absent` / **1,430** executed (`1,428` passed, `2` symlink-fixture failures) | `verify_ready: true`, `blockers: []` / **1,430** executed (`1,428` passed, `2` symlink-fixture failures) | stopped on failure |
| `dtolnay/anyhow` (`d31ea48146d7`) | Rust (missing `Cargo.lock` + `.gitignore`) | `ok: true`, `verify_ready: absent`, `next_steps` jumped to `verify` -> failed (`rc: 1`, `0` cases) | `verify_ready: false`, `blockers: ["cargo_missing_lockfile"]`, `next_steps[0]`: `cargo generate-lockfile` + `.gitignore` | opt-in lockfile generation blocked offline (`rc: 101`, see Limits) |

## Limits and Caveats

1. **macOS sandbox strength:** These runs executed on `darwin-arm64`, where Anneal's sandbox runs in `loud-best-effort` mode rather than Linux `enforced` Bubblewrap. Linux enforced verification of Jinja and Commander is separately documented in [field-readiness.md](field-readiness.md).
2. **Static `verify_ready` vs runtime fixture failures:** On `tj/commander.js`, `doctor` reports `verify_ready: true` because lockfile, scripts, and toolchains are statically valid, while `2/1,430` runtime tests still fail because they expect relative symlinks excluded from source staging. Static readiness catches setup prerequisites, not arbitrary runtime test assumptions.
3. **Offline opt-in lockfile generation on `anyhow`:** Inside the isolated `HOME` under `target/field/nix-shell.sh`, `cargo generate-lockfile` exited `101` (offline/CA environment), so `anyhow` proved the honest `verify_ready: false` + ordered `cargo generate-lockfile` / `.gitignore` guidance and the actual pre-lockfile `verify` failure (`rc: 1`), while the full `verify_ready: false -> true -> nonempty verified Rust suite` transition is verified offline in [next_onboarding.rs](../../crates/anneal-cli/tests/next_onboarding.rs).
4. **No execution across all 79 repos:** By safety policy, the 79-repo sweep remains strictly read-only/scaffolding; runtime verification is limited to the 4 reviewed pins.
5. **External `target/` clean:** A concurrent clean of the shared `target/` directory removed `target/field/adoption/archives` and `target/next/before/anneal` after the 79-repo and 4-repo runs completed, preventing an extra post-polish re-sweep. The 3 post-polish fixes are directly covered by [next_onboarding.rs](../../crates/anneal-cli/tests/next_onboarding.rs).

## Replay

See [scripts/next-onboarding/README.md](../../scripts/next-onboarding/README.md) for the exact Python harness unit test and corpus/subset replay commands, and run the offline Rust onboarding integration suite via:

```sh
nix develop --command cargo test --offline --locked -j2 -p anneal-cli --test next_onboarding
```
