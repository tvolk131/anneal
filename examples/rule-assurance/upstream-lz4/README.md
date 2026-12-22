# Pinned Upstream Integration: `lz4/lz4` v1.10.0

This workspace validates a real upstream C project (`lz4/lz4` v1.10.0) using the **exact same public reproducibility validation framework** as the offline onboarding example.

It reuses the digest-pinned commit SHA and archive SHA-256 from [`scripts/fixtures/corpus/sources/BUILD.anneal`](../../../scripts/fixtures/corpus/sources/BUILD.anneal):

- **Repository:** `lz4/lz4`
- **Commit (`rev`):** `ebb370ca83af193212df4dcbadcc5d87bc0de2f0`
- **Archive SHA-256 (`sha256`):** `eb1a93e934d4fd29df6e2061ba0bf447568561764d758f4a5662c0e29370ffa9`

## Network posture

- The first fetch downloads the pinned GitHub tarball and verifies its SHA-256 before CAS admission.
- Once cached in Anneal's content-addressed store, subsequent builds and checks run offline.
- In [`scripts/rule-assurance/manifest.toml`](../../../scripts/rule-assurance/manifest.toml), these checks are marked `requires_network = true` and `suite = "upstream"` so offline runs skip them cleanly unless `--include-network` is passed.

## Commands

Run from `examples/rule-assurance/upstream-lz4/` inside `nix develop`:

```sh
# Check real upstream C build + custom .bzl manifest + stock packaging
anneal reproducibility check //:lz4_readme_compressed --replicates 2 --json
anneal reproducibility check //:lz4_release_tar --replicates 2 --json
anneal reproducibility check //:lz4_release_oci --replicates 2 --json

# Check the negative control (flawed upstream manifest, exits 1)
anneal reproducibility check //:lz4_release_manifest_flawed --replicates 2 --json

# Or run all upstream checks through the reusable assurance harness
python3 ../../../scripts/rule-assurance/validate.py --suite upstream --include-network
```
