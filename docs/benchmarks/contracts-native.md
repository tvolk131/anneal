# Rust → PyO3/maturin → Python Extension Testing (`contracts-native`)

Sanitized empirical evidence for building, staging, importing, and contract-testing a
real compiled Rust PyO3/maturin Python extension under Anneal versus a clean native
`maturin` workflow.

## 1. Pinned Upstream Target & Environment

- **Upstream repo**: `PyO3/maturin` (`v1.16.0`, commit `3bec0a32ae2b67ad4fac0194f762f44141e51473`)
- **Archive SHA-256**: `da9b05ed82a0306692241c6851d631aa4cbe0bf6fa0b40adffebdbcc87629045`
- **Subtree**: `test-crates/pyo3-mixed` (mixed Rust `cdylib` + Python wrapper package, 15 locked crates)
- **Host OS / Arch**: `Darwin 27.2.0` / `arm64`
- **Toolchain**: `rustc 1.95.0 (59807616e 2026-04-14) (built from a source tarball)`, `Python 3.13.13`, `uv 0.11.16 (aarch64-apple-darwin)`, native `maturin 1.12.6`
- **Anneal binary**: `<REPO_ROOT>/target/field/after/anneal` (with sibling `anneal-rustc-wrapper`, zero rebuild)
- **Peak scratch size**: `402.0 MiB` (budget `<= 1638.4 MiB`; cleaned up: `True`)

## 2. Side-by-Side Comparison: Anneal vs Clean Native (`maturin`)

| Scenario | Anneal (hermetic) | Native (`maturin` + Python) | Key Proof |
| --- | --- | --- | --- |
| Cold build + Python test | 24.08s (exit `0`, 5 cases) | 19.01s (build 18.90s + import 0.11s, exit `0`) | Real Mach-O `cdylib` (989,232 B) imported into Python |
| Loaded extension SHA-256 | `ccfd53ed0070` (`pyo3_mixed/pyo3_mixed.so`) | `201c4971a673` (`pyo3_mixed.cpython-313-darwin.so`, editable) | Exact path & bytes verified; no `libpython` linkage |
| Stale installed copy isolation | **Isolated & Passed** (0.47s, exit `0`) | **False Pass on stale editable `.so`** (0.08s, exit `0`, old `ced45135f705`) | Anneal ignores poisoned `.venv` & in-tree `.cpython-*.so` (`23b4871f7653`) |
| Internal Rust edit | 10.27s (exit `0`, new `1612a5620fb1`) | 3.79s (exit `0`, new `ced45135f705`) | Recompiled binary digest changed; Python contract still passes |
| Incompatible Rust change | Rust build exit `0` (8.60s); Python test **FAILED** (`exit 1`, 3 failed: `TypeError: get_21() missing 1 required positional argument: 'scale'`) | Only fails after manual `maturin develop` (2.92s, exit `1`) | Rust accepts breaking arity change; Python rejects it with `TypeError` |
| Recovery to baseline | 0.43s (exit `0`, cargo cached=`True`, stage cached=`True`) | 2.15s (exit `0`, recompile + reinstall) | Exact baseline SHA-256 `ccfd53ed0070` restored from CAS |

## 3. Incremental Mode & Full Verify

- **Anneal incremental internal edit** (`--exec-mode incremental`): `5.76s` (exit `0`, receipt `35c6646115f5`, local action hits=32/36, rustc hits=0, misses=0).
- **Anneal `verify --full`**: `7.60s` (exit `0`), exercising both `cargo_workspace` (`check`/`test`/`build`) and `python_workspace` (`check`/`test`).

## 4. Loaded Path, Bytes & Linkage Proofs

### Anneal compiled extension (`otool -L`)
```text
<SCRATCH>/anneal-ws/py/pyo3_mixed/pyo3_mixed.so:
	@rpath/pyo3_mixed.so (compatibility version 0.0.0, current version 0.0.0)
	/nix/store/<NIX_HASH>-libiconv-113/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1345.100.2)
```

### Native `maturin develop` extension (`otool -L`)
```text
<SCRATCH>/native/pyo3-mixed/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so:
	@rpath/pyo3_mixed.cpython-313-darwin.so (compatibility version 0.0.0, current version 0.0.0)
	/nix/store/<NIX_HASH>-libiconv-113/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)
	/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1345.100.2)
```

### Stale Installed Copy Isolation Proof

1. Compiled a real poisoned Mach-O `cdylib` (`get_21() -> 999`, verified directly to return `get_42() == 1998`, SHA-256 `23b4871f7653bfed6217b9103f3e22107159caa2e73c4c848e1dfe7353f36288`).
2. Planted that poisoned extension in BOTH `py/.venv/lib/python3.13/site-packages/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so` and `py/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so` inside the workspace directory.
3. Ran `anneal test //py:contract_test` with `ANNEAL_FORBIDDEN_STALE_SHA256=23b4871f7653bfed6217b9103f3e22107159caa2e73c4c848e1dfe7353f36288`: Anneal ignored both workspace decoys, staged only the freshly compiled `pyo3_mixed/pyo3_mixed.so` (`ccfd53ed0070afc6a823800188279f8ee83711d2c9fdeace04a4cbd0c51e98ff`), and passed all 5 contract assertions (`get_42() == 42`).
4. By contrast, in the native `maturin` workspace, applying the breaking Rust edit and running Python tests without re-running `maturin develop` exited `0` (`get_42() == 42`), silently executing the stale installed copy at `<SCRATCH>/native/pyo3-mixed/pyo3_mixed/pyo3_mixed.cpython-313-darwin.so`.

## 5. Concrete Limitations

1. **No first-class `maturin` wheel/packaging rule in Anneal**: Anneal builds the Rust `cdylib` cleanly via `cargo_workspace` (`features = ["pyo3/extension-module"]`, `native_libs = ["python"]`), but staging the shared library into Python's package tree (`lib<name>.dylib`/`.so` → `<pkg>/<mod>.so`) currently requires a small `genrule` (`stage_extension.py`) and does not emit a PEP 427 `.whl` or console entry-point wrappers (`[project.scripts]` such as `print_cli_args`).
2. **Darwin link flags must be overlaid in `.cargo/config.toml`**: `maturin` automatically supplies `-C link-arg=-undefined -C link-arg=dynamic_lookup` on macOS. Under `cargo_workspace` (where `RUSTFLAGS` is reserved for Anneal axes), an explicit `.cargo/config.toml` overlay (`cargo_ext.toml`) is required on Darwin—and setting `-Wl,-install_name,@rpath/pyo3_mixed.so` is necessary to keep Anneal's transient sandbox path out of Mach-O `LC_ID_DYLIB`. Note also that enabling non-default `RUSTFLAGS`-emitting axes (`--lto`, `--sanitizer`, `--coverage`, non-full `--debug-info`) overrides `.cargo/config.toml` target rustflags in Cargo.
3. **Portable `.so` suffix vs ABI-tagged `.cpython-<ver>-<platform>.so`**: Staging as `<mod>.so` works across macOS and Linux because `importlib.machinery.EXTENSION_SUFFIXES` includes `.so` after `.cpython-*` and `.abi3.so`. Inside Anneal's clean sandbox no stale `.cpython-*.so` coexists, so `.so` always resolves uniquely; however, if a developer materializes into a dirty tree containing an older `maturin develop` `.cpython-313-darwin.so`, Python's suffix search order will prefer the older `.cpython-*` file over `.so`.
4. **ABI / interpreter coupling**: Without `abi3`, the compiled `cdylib` targets the exact Nix Python minor version (`3.13`) mounted via `native_libs = ["python"]`. Cross-version Python matrices require multiple Python toolchains or `pyo3/abi3-*`.
5. **Rust `cargo_workspace` unit tests vs `extension-module`**: Compiling with `features = ["pyo3/extension-module"]` suppresses linking `libpython`; pure-Rust unit tests that call into `pyo3` APIs without a Python interpreter require a separate `cargo_workspace` target without `extension-module` (or `auto-initialize`), whereas `pyo3-mixed` has 0 Rust unit tests so `verify --full` succeeds.
6. **macOS Mach-O debug `cdylib` non-determinism across workspaces**: Even with `-Wl,-install_name,@rpath/pyo3_mixed.so`, Darwin `ld` embeds transient sandbox paths in Mach-O `N_OSO` debug map entries and `LC_UUID` in debug `cdylib` outputs. Rebuilding the same `INTERNAL_EDIT_LIB_RS` in a second workspace sharing the same Anneal store triggered Anneal's action-cache divergence quarantine (`output target/debug/libpyo3_mixed.dylib diverged`). Cross-workspace binary determinism on Darwin therefore requires stripping/normalizing Mach-O debug maps (or `--debug-info none` / normalized linking), and the incremental comparison uses its own store.
7. **macOS sandbox & Nix dylib closure**: On macOS, Anneal runs with `loud-best-effort` sandboxing (unlike Linux Bubblewrap namespaces), and the compiled `.dylib` dynamically links Nix `libiconv.2.dylib` from `/nix/store/...`, so the binary is tied to the Nix closure rather than a standalone `auditwheel`/`delocate` redistributable wheel.

## 6. Reproducing

```bash
# Offline harness unit tests (no network, no builds):
python3 -m unittest discover -s scripts/contracts-native -p 'test_*.py' -v

# Full opt-in study inside Nix dev shell (cleans scratch automatically):
nix develop --command python3 scripts/contracts-native/run_study.py --run --write-docs
```
