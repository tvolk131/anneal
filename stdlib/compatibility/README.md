# Compatibility Kit

These are consumer-owned backward compatibility test macros for Anneal. Each
test compares exactly two inputs, `previous` and `current`, plus optional
probes that the consumer recorded. Producers never list their consumers.

| File | Purpose |
| --- | --- |
| `compat.bzl` | Macros: `openapi_compat_test`, `json_schema_compat_test`, `cli_compat_test`, `protobuf_compat_test`, `protobuf_descriptor_set`; for released artifacts `migration_compat_test`, `abi_compat_test`, `sdk_compat_test`, `config_compat_test`, plus the build helpers `protobuf_python_sdk` and `c_shared_library` |
| `compat.py` | Engine: standard-library Python, with TAP 13 output and stable diagnostic codes |
| `surfaces.py` | Engine for migrated databases (PostgreSQL), native C ABI, generated Python SDKs and config formats. It reuses `compat.py`'s report, rules and exit codes |
| `BUILD` | Exposes `//compat:engine` and `//compat:surfaces` |
| `tests/` | Offline tests. These are not needed in consuming workspaces |

To drop the kit in, copy it into the consuming workspace:

```sh
mkdir -p compat && cp stdlib/compatibility/{BUILD,compat.bzl,compat.py,surfaces.py} compat/
```

Then load the macros from `//compat:compat.bzl`.

The engine exits 0 when the versions are compatible, or broken for exactly
the `expect_break` causes. It exits 1 when they are incompatible, or broken
for the wrong cause. It exits 2 when the input is outside the supported
subset or a probe is invalid; this fails closed. See
[`docs/compatibility.md`](../../docs/compatibility.md) for the rules, the
codes and the limitations. See
[`examples/compatibility/`](../../examples/compatibility/) for a working
workspace, and
[`examples/outcome-compatibility/`](../../examples/outcome-compatibility/) for
the released-artifact kits against real Umami, zlib, googleapis-common-protos
and PostgreSQL releases.

To run the offline tests:

```sh
python3 -I stdlib/compatibility/tests/test_compat.py   # Python >= 3.9
COMPAT_PYLIB=<dir containing google/> python3 -I stdlib/compatibility/tests/test_compat.py
python3 -I stdlib/compatibility/tests/test_surfaces.py
# Optional parts: a C compiler on PATH (ABI), postgres binaries (migrations),
# protobuf runtime for the generated-SDK case. Missing tools skip those tests.
COMPAT_PG_BIN=<dir with initdb and postgres> COMPAT_PYLIB=<dir containing google/> \
  python3 -I stdlib/compatibility/tests/test_surfaces.py
```
