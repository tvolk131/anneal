# Package manager compatibility: pnpm, npm and uv

The [macOS arm64](history.zip "ZIP member confidence-packages.jsonl") and
[Linux arm64](history.zip "ZIP member confidence-packages-linux.jsonl") runs each produced the
expected outcome for all 21 cases. Eleven installs matched the native
tool, nine unsupported inputs were refused, and one unreviewed pnpm
dependency build behaved differently. The timing table below is for macOS.

This report checks that `pnpm_workspace`, `npm_workspace` and
`python_workspace` install the same dependencies as the native package
managers, and that they refuse input they cannot reproduce instead of
installing something different.

## Method

`scripts/confidence-packages/run.sh` generates one small project per case
under `target/confidence/packages/harness`. Every case goes through the same
steps:

1. Lock the project with the native tool (`pnpm install --lockfile-only`,
   `npm install --package-lock-only` or `uv lock`).
2. Install and test a copy natively (`pnpm install --frozen-lockfile`,
   `npm ci` or `uv sync --frozen`). A fingerprint script records every
   resolved package: `name@version` and a hash of its installed files.
   [`fingerprint.cjs`](../../scripts/confidence-packages/fingerprint.cjs)
   follows Node resolution, so pnpm's isolated and hoisted layouts and npm's
   flat layout give the same result for the same packages.
   [`fingerprint.py`](../../scripts/confidence-packages/fingerprint.py) skips
   launchers, bytecode and install records, which name the environment's
   location. It also runs each listed console script.
3. Copy the project without `node_modules` or `.venv`, add a `BUILD` file and
   run `anneal test //:app`. Inside the sandbox the test recomputes the
   fingerprint and fails on any difference from step 2.

Some cases change the project after locking. An edit to both copies checks
that native and Anneal both refuse it. An edit to the Anneal copy only covers
input that native tools would handle by downloading something, such as a
different pinned pnpm.

Verdicts:

| Verdict | Meaning |
|---|---|
| `match` | Anneal's test passed: it installed the same packages with the same file contents |
| `refused` | Anneal failed with the expected message |
| `documented` | Anneal deliberately differs from native in a way the case describes |
| `divergence` | Anneal installed different packages or files |
| `regression` | Anneal failed where native succeeded |
| `silent-accept` | Anneal accepted input it should refuse |
| `unclear-refusal` | Anneal failed, but without the expected message |
| `leak` | A credential from the project appeared in Anneal's output |
| `native-unexpected` | The native tool did not behave as the case assumes |
| `harness-error` | The case could not be set up |

Any verdict other than `match`, `refused` or `documented` makes the run fail.
`run.sh --self-test` checks the fingerprints and the verdicts offline, without
Anneal. Every run creates a private temporary directory under the work
directory. Only the trial directory is removed at exit. The reports stay
in `results.jsonl` and `results.md` unless `--record` is given. A full run needs network
access to registry.npmjs.org and pypi.org. On macOS it took 42 s and used
23 MiB.

```sh
cargo build -p anneal-cli --locked
scripts/confidence-packages/run.sh            # all cases
scripts/confidence-packages/run.sh --only pnpm-patch
scripts/confidence-packages/run.sh --record   # update this report and the .jsonl
```

## Cases

| Case | Checks |
|---|---|
| `pnpm-basic`, `npm-basic`, `uv-basic` | Plain registry dependencies. `uv-basic` also runs the `pyflakes` launcher from the restored environment |
| `pnpm-patch` | A `patchedDependencies` patch changes the installed file exactly as natively |
| `pnpm-pnpmfile` | A `.pnpmfile.cjs` `readPackage` hook applies, and its lockfile checksum matches |
| `pnpm-local-tarball` | A `file:vendor/*.tgz` dependency |
| `pnpm-build-unreviewed` | A dependency install script with no `allowBuilds` entry: native pnpm 11 fails, Anneal installs without the build |
| `pnpm-build-denied` | `allowBuilds: {builder: false}` installs without the build, as natively |
| `pnpm-build-approved` | `allowBuilds: {builder: true}` is refused until `skip_dependency_builds` acknowledges it |
| `pnpm-hoisted` | `nodeLinker: hoisted` |
| `pnpm-workspace` | A workspace member linked with `workspace:*` |
| `pnpm-pnp` | `nodeLinker: pnp` is refused |
| `pnpm-lockfile-v6` | A lockfile from another pnpm major is refused |
| `pnpm-pin-mismatch` | `packageManager: pnpm@10.0.0` is refused, since pnpm would download it |
| `pnpm-yarn-pin` | `packageManager: yarn@…` is refused natively and by Anneal |
| `npm-npmrc` | A `.npmrc` with registry and `legacy-peer-deps` settings |
| `npm-literal-token` | A literal `_authToken` is refused without echoing it |
| `npm-workspaces` | npm workspaces are refused |
| `uv-python-version` | `.python-version` naming the toolchain's minor version |
| `uv-python-version-mismatch` | `.python-version` naming another version is refused natively and by Anneal |
| `uv-required-version` | `required-version = ">=99"` is refused natively and by Anneal |

## Results

<!-- results:start -->
- Platform: Darwin arm64
- Tools: node v22.22.3, npm 10.9.8, pnpm 11.1.2, uv 0.11.16, python 3.13.13
- Anneal binary sha256: `e970bbdd890e1b98`

| Case | Manager | Native | Anneal | Verdict | Detail |
|---|---|---|---|---|---|
| `pnpm-basic` | pnpm | pass (0.88 s) | pass (2.04 s) | **match** | same resolved packages as native |
| `pnpm-patch` | pnpm | pass (0.74 s) | pass (1.92 s) | **match** | same resolved packages as native |
| `pnpm-pnpmfile` | pnpm | pass (0.92 s) | pass (1.94 s) | **match** | same resolved packages as native |
| `pnpm-local-tarball` | pnpm | pass (0.7 s) | pass (1.91 s) | **match** | same resolved packages as native |
| `pnpm-build-denied` | pnpm | pass (0.75 s) | pass (1.33 s) | **match** | same resolved packages as native |
| `pnpm-build-unreviewed` | pnpm | fail (0.47 s) | pass (1.1 s) | **documented** | native pnpm 11 fails with ERR_PNPM_IGNORED_BUILDS; Anneal installs without the build, as for allowBuilds false (the lockfile does not record which packages have install scripts) |
| `pnpm-build-approved` | pnpm | pass (0.69 s) | fail (0.05 s) | **refused** | refused with 'skip_dependency_builds' |
| `pnpm-hoisted` | pnpm | pass (0.62 s) | pass (2.72 s) | **match** | same resolved packages as native |
| `pnpm-workspace` | pnpm | pass (0.68 s) | pass (1.81 s) | **match** | same resolved packages as native |
| `pnpm-pnp` | pnpm | pass (0.34 s) | fail (0.05 s) | **refused** | refused with 'nodeLinker' |
| `pnpm-lockfile-v6` | pnpm | pass (0.61 s) | fail (0.05 s) | **refused** | refused with 'only version 9.0' |
| `pnpm-pin-mismatch` | pnpm | pass (0.62 s) | fail (0.15 s) | **refused** | refused with 'pins pnpm@10.0.0' |
| `pnpm-yarn-pin` | pnpm | fail (0.22 s) | fail (0.16 s) | **refused** | refused with 'packageManager yarn@4.5.0' |
| `npm-basic` | npm | pass (0.56 s) | pass (0.88 s) | **match** | same resolved packages as native |
| `npm-npmrc` | npm | pass (0.49 s) | pass (0.87 s) | **match** | same resolved packages as native |
| `npm-literal-token` | npm | pass (0.55 s) | fail (0.06 s) | **refused** | refused with 'literal `//registry.npmjs.org/:_authToken`' |
| `npm-workspaces` | npm | pass (0.26 s) | fail (0.05 s) | **refused** | refused with 'npm workspaces are unsupported' |
| `uv-basic` | uv | pass (0.77 s) | pass (1.23 s) | **match** | same resolved packages as native |
| `uv-python-version` | uv | pass (0.24 s) | pass (0.76 s) | **match** | same resolved packages as native |
| `uv-python-version-mismatch` | uv | fail (0.21 s) | fail (0.35 s) | **refused** | refused with '.python-version requests 3.10' |
| `uv-required-version` | uv | fail (0.02 s) | fail (0.21 s) | **refused** | refused with 'Required uv version' |
<!-- results:end -->

## Findings

Native behavior that shaped the rules, measured with pnpm 11.1.2, npm 10.9.8
and uv 0.11.16:

- **pnpm `packageManager`.** pnpm 11 downloads whatever exact version
  `packageManager` pins, and `manage-package-manager-versions=false` does not
  stop it. Offline, this fails with an unclear "Failed to resolve pnpm@x in
  package mirror". The install and store seed now check the pin against the
  toolchain's own `package.json` first.
- **pnpm patches and hooks.** The lockfile records only a hash for each
  patch and for the pnpmfile, so before this change the store seed failed
  with `ERR_PNPM_PATCH_NOT_FOUND`. With a pnpmfile, the install failed with
  `ERR_PNPM_LOCKFILE_CONFIG_MISMATCH`, and with a `file:` tarball the seed
  failed with `ENOENT`. All three are now staged.
- **pnpm dependency builds.** pnpm 11 ignores `onlyBuiltDependencies`. It
  fails an install with `ERR_PNPM_IGNORED_BUILDS` when a dependency's install
  script is neither allowed nor denied in `allowBuilds`. Anneal cannot see
  that case at analysis time, because the version 9 lockfile does not record
  which packages have install scripts. It installs without the build, as if the
  build were denied (`pnpm-build-unreviewed`). An approved build is refused
  until the target lists it in `skip_dependency_builds`.
- **pnpm `.npmrc`.** pnpm 11 ignores every non-authentication setting in
  `.npmrc`, including `node-linker`, `virtual-store-dir` and `modules-dir`.
  Only `pnpm-workspace.yaml` needs checking.
- **pnpm layouts.** `nodeLinker: pnp` failed in the store seed, and
  `sharedWorkspaceLockfile: false` failed with `ERR_PNPM_NO_LOCKFILE`. Both
  are now refused at analysis. `hoisted`, `isolated` and
  `injectWorkspacePackages` work.
- **uv `required-version`.** `UV_NO_CONFIG`, which keeps user configuration
  out of the sandbox, also makes uv skip the project's `required-version`.
  Passing the setting with `--config-file` enforces it again.
- **venv relocation (macOS).** Two checkouts with separate stores produced
  the same environment tree digest. A test found no build path in `.venv`,
  and the `pyflakes` launcher ran from the restored environment.

### npm warm build directories

A probe ran an incremental npm build script repeatedly
(`--exec-mode incremental`; without git changes every target runs hermetic).
The probe edited sources, toggled `.npmrc` `bin-links=false`, and had the
script write into `node_modules/semver/`. Every run saw the expected state:

- Source edits reused the same warm directory (same inodes).
- The `.npmrc` change reinstalled. The warm `node_modules` lost and then
  regained `.bin/semver` without a stale copy. The warm shard is keyed by the
  lockfile, not `.npmrc` or `package.json`, so the private copy is resynced to
  the new install rather than replaced by a new shard.
- A write inside a package stays in the kept directory until the next run,
  which starts from a fresh directory (new inodes) and never sees it.
  Later runs reuse that directory again. A tool that writes into package
  directories on every run therefore never gets warm reuse. This costs time
  but cannot change the result.

No correctness gap was found. The Linux bind-mount path was not probed.

See the rule references for the resulting behavior:
[pnpm](../pnpm-workspace.md#compatibility-gates),
[npm](../npm-workspace.md#project-npmrc) and
[uv](../python-workspace.md).
