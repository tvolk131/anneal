# Native verification on FastAPI and ipywidgets

[The prior handoff study](agent-polyglot-setup.md) found edits that
passed the managed graph while breaking behavior in the corresponding
project. We replayed four such faults against the same code. The
[combined command](../verify.md#run-declared-native-checks) caught all four.
**Each repaired checkout returned both `ok: true` and `complete: true`.**

The saved evidence predates strict verification. Current releases report
`managed_ok: true` and `ok: false` when the graph passes and required host
checks are pending. The historical results below describe the measured binary.

## Faults and controls

Each trial changed one file. Both affected and full managed verification
returned `ok: true` and `complete: false` with the configured native check
pending. We independently ran the host command and then invoked
`anneal verify --with-native --full --json`. Both detected the expected
failure and exited 1. The host command ran again after each repair.

| Project | Edit | Evidence from the native check |
| --- | --- | --- |
| FastAPI | Restore the earlier TypeScript client | Missing `readonly has_description: boolean` |
| FastAPI | Add an optional `probe_field` to the response model | Missing `probe_field?: string \| null` |
| FastAPI | Change the client title type to a number | Regenerated title type was a string |
| ipywidgets | Invert the major version check in `Widget.handle_comm_opened` | 7 failures and 312 passes, then 319 passes after repair |

The focused widget command ran five passing tests in `test_widget.py`.
The peer tests lived in `test_protocol_version.py`. The full suite caught
the error. This is why a filename match alone is insufficient evidence
for a compatibility change.

Two controls tested the boundary between managed and native work.

* With ignored FastAPI generated files absent, all seven managed actions
  passed. The host check reported a missing Python module. No ignored
  files were generated automatically. Separate `anneal setup` and
  `anneal setup --check` restored the combined pass.
* Changing the tracked ipywidgets TypeScript protocol to `2.9.0` failed
  `//packages/base:generated_version_check`. The Python suite was
  `blocked` with a null exit code. Restoring the file restored the pass.

The graph has four auxiliary file groups in FastAPI and 32 in ipywidgets.
All their files were staged by selected actions. They are reported as
`scope.input_groups` and require no separate action. This is a statement
about inputs. The two native checks cover only the suites configured below.
The study did not run a live database, a browser or the full frontend CI.

## Host commands

The [replay script](../../scripts/replay-native-checks.py) appends one
`[[verify.native]]` entry to each trusted scratch checkout. In FastAPI,
`client_openapi_diff` exports the production OpenAPI schema with synthetic
credentials. It copies the client to a temporary directory, runs the
project's `openapi-ts` and Biome there and compares the result with the
checkout. The comparison covers regenerated files. An obsolete file that
the generator leaves untouched can escape this check.

In ipywidgets the entry runs the full Python package tests.

```toml
[[verify.native]]
name = "python_pytest"
cwd = "python/ipywidgets"
argv = ["env", "PYTHONPATH=.", "../../.venv/bin/python", "-m", "pytest", "-q"]
```

## Repeat

Review the [study patches](../../scripts/fixtures/native-checks) and script
before running host code. Use a trusted machine with the dependencies in
the local uv and npm caches. FastAPI 0.8.0 used Python 3.12, a frozen uv
sync and npm ci with install scripts disabled. ipywidgets 8.1.7 used
Python 3.13 with pytest and ipykernel below version 7. The study ran on
macOS arm64 with the Nix manifest, Node 22 and a debug CLI.

```sh
nix develop
cargo build --offline --locked -p anneal-cli -p anneal-rustc-wrapper
python3 scripts/replay-native-checks.py --fetch --jsonl target/native-replay.jsonl
python3 scripts/replay-native-checks.py --jsonl target/native-repeat.jsonl
```

`--fetch` permits downloading missing upstream tag archives. Provisioning
uses offline package-manager caches. To supply archives manually, place
`fastapi-0.8.0.tar.gz` and `ipywidgets-8.1.7.tar.gz` under
`target/native-study/tarballs`. The runner verifies SHA-256 hashes and
upstream Git tree IDs before applying the original f2 + f5 and w1 + w4
patches. It uses disposable checkouts, deletes their local Anneal stores
and resets generated inputs. Keep local work outside that scratch area.

[Seven JSONL records](native-checks.jsonl) capture the CLI, archive and
patch hashes, tree IDs and six trials. Raw logs stay in
`target/native-study/logs`. Timings reflect concurrent activity on the
machine. These trials test detection and recovery.
