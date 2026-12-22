# contracts-native — Rust → PyO3/maturin → Python Extension Testing

Standalone Anneal workspace demonstrating end-to-end Rust → PyO3/maturin → Python
native extension testing against a reviewed, digest-pinned upstream mixed
Rust/Python package.

## Pinned Upstream Target

- Repository: `PyO3/maturin`
- Tag / Commit: `v1.16.0` (`3bec0a32ae2b67ad4fac0194f762f44141e51473`)
- Archive SHA-256: `da9b05ed82a0306692241c6851d631aa4cbe0bf6fa0b40adffebdbcc87629045`
- Subtree: `test-crates/pyo3-mixed`

## Target Graph

1. `//:maturin_upstream` (`github_repository`) — fetches and SHA-256-verifies the pinned upstream archive.
2. `//:pyo3_mixed_upstream` (`subtree`) — extracts `test-crates/pyo3-mixed`.
3. `//:pyo3_mixed_sources` (`overlay_tree`) — overlays `.cargo/config.toml` (`cargo_ext.toml`) supplying Darwin `-undefined dynamic_lookup` and `@rpath/pyo3_mixed.so` install-name link flags (matching `maturin` on macOS) without mutating upstream Rust or Python files.
4. `//:pyo3_mixed_ext` (`cargo_workspace`) — offline Cargo build with `features = ["pyo3/extension-module"]` and `native_libs = ["python"]`, exposing `[lib:pyo3-mixed]`.
5. `//:pyo3_mixed_package` (`genrule`) — stages the upstream `pyo3_mixed/` Python package, upstream `tests/test_pyo3_mixed.py`, the freshly compiled cdylib as `pyo3_mixed/pyo3_mixed.so`, and a deterministic `extension_receipt.json` recording the exact SHA-256, size, and Mach-O/ELF binary format.
6. `//py:contract_test` (`python_workspace`) — runs Python contract tests in a sealed `.venv` (`--no-install-workspace`), proving loaded file path, exact SHA-256 byte match, stale installed copy isolation, upstream `test_get_42`, and Rust↔Python FFI behavior.

## Running

Inside `nix develop` (from the repository root):

```bash
./target/debug/anneal \
  --workspace-root examples/contracts-native \
  --store-dir target/contracts/native/store \
  test //py:contract_test
```

For the full repeatable comparison experiment (loaded path/bytes, stale installed
copy isolation, internal edit, incompatible change rejection, recovery, and
native `maturin` comparison), see `scripts/contracts-native/run_study.py` and
`docs/benchmarks/contracts-native.md`.
