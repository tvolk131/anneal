# Rule Assurance Onboarding Example

This standalone, offline Anneal workspace demonstrates that **stock first-party rules** (`tar_pkg`, `oci_image`) and **third-party `.bzl` custom generators** are validated through the **exact same public framework**:

```sh
anneal reproducibility check //:target --replicates 2 --json
```

See the full adoption guide in [`docs/rule-assurance.md`](../../docs/rule-assurance.md).

## Targets in this workspace

| Target | Origin | Rule | Expected (`standard`) | Expected (`normalized`) | Purpose |
|---|---|---|---|---|---|
| `//:stock_tar` | Stock | `tar_pkg` | `match` (`0`) | `match` (`0`) | Reproducible gzip tarball of static inputs |
| `//:stock_oci` | Stock | `oci_image` | `match` (`0`) | `match` (`0`) | Reproducible daemonless OCI image |
| `//:custom_manifest` | Third-party `.bzl` | `release_manifest` | `match` (`0`) | `match` (`0`) | Deterministic custom Python generator (`tools/gen_manifest.py`) |
| `//:custom_release_tar` | Mixed (`.bzl` -> stock) | `release_bundle` (`tar_pkg`) | `match` (`0`) | `match` (`0`) | Stock `tar_pkg` consuming `//:custom_manifest` |
| `//:custom_release_oci` | Mixed (`.bzl` -> stock) | `release_bundle` (`oci_image`) | `match` (`0`) | `match` (`0`) | Stock `oci_image` consuming `//:custom_manifest` |
| `//:flawed_manifest` | Third-party `.bzl` | `release_manifest_flawed` | `divergent` (`1`) | `divergent` (`1`) | Deliberately flawed generator (clock, UUID, cwd/pid, unsorted readdir) |
| `//:flawed_release_tar` | Mixed (`.bzl` -> stock) | `release_bundle` (`tar_pkg`) | `divergent` (`1`) | `divergent` (`1`) | Shows upstream flaw propagating into stock `tar_pkg` |
| `//:cooperative_manifest` | Third-party `.bzl` | `release_manifest_cooperative` | `divergent` (`1`) | `match` (`0`) | Honors `SOURCE_DATE_EPOCH`; repaired by `--execution-policy normalized` |
| `//:verify_bundle_contents` | Test | `command_test` | — | — | Verifies generated manifest, tar, and OCI contents |

## Quick commands

Run from `examples/rule-assurance/` inside `nix develop`:

```sh
# 1. Validate a stock packaging rule
anneal reproducibility check //:stock_tar --replicates 2 --json

# 2. Validate a deterministic third-party .bzl rule
anneal reproducibility check //:custom_manifest --replicates 2 --json

# 3. Catch the deliberately flawed third-party rule (exits 1)
anneal reproducibility check //:flawed_manifest --replicates 2 --json

# 4. Inspect the minimal fix diff
cat fixes/gen_manifest_flawed.patch

# 5. Compare standard vs normalized policy on a cooperative SOURCE_DATE_EPOCH tool
anneal --execution-policy standard reproducibility check //:cooperative_manifest --replicates 2 --json
anneal --execution-policy normalized reproducibility check //:cooperative_manifest --replicates 2 --json

# 6. Run the full manifest via the reusable validation harness
python3 ../../scripts/rule-assurance/validate.py --manifest assurance.toml
```

## Real upstream integration

See [`upstream-lz4/`](upstream-lz4/README.md) for a digest-pinned upstream `lz4/lz4 v1.10.0` C compilation + custom `.bzl` manifest + stock `tar_pkg` & `oci_image` example validated by the same harness.
