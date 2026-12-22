# Deployment contract study: app requirements vs. Helm manifests

Opt-in, local-only. `examples/contracts-deploy` renders a reviewed, digest-pinned
upstream Helm chart, parses the real manifests, and checks them against the
app's declared requirements and the release archive. Nothing is deployed; no
cluster, registry or credential is contacted.

## Graph

| Target | Rule | What it does |
| --- | --- | --- |
| `//:upstream` | `github_repository` | stefanprodan/podinfo 6.7.1, commit `6b7aab8a`, archive sha256 `e3caaabe…`. Only `charts/podinfo` is used. |
| `//:pyyaml` | `http_archive` | PyYAML 6.0.2 sdist, sha256 `d584d9ec…`; pure-Python `lib/yaml` only. |
| `helm` toolchain | `anneal.toml` pinned archive | Helm v3.16.4 (`macos-aarch64`, `linux-aarch64`, `linux-x86_64`), checksums from upstream `.sha256sum` sidecars. |
| `//:rendered` | `genrule` | `helm template` of the upstream chart with `deploy/values.yaml`, network denied. |
| `//:deploy_contract` | `genrule` | PyYAML `safe_load_all` of every document → normalized JSON (container env names, ports, `--port`, `/release/` references, Service ports). The cutoff point. |
| `//:release` | `tar_pkg` | Release archive (`release/ui/index.html`, `release/config/features.yaml`). |
| `//:env_contract` | `command_test` | Every `required_env` in `app/requirements.json` is set on the container. |
| `//:port_contract` | `command_test` | `listen_port` matches the http containerPort, `--port`, and the Service `http` targetPort. |
| `//:asset_contract` | `command_test` | Every required release asset, and every `/release/…` path the Deployment references, is in `release.tar`. |

## Results (darwin-arm64, prebuilt `target/field/after/anneal`, cold store)

From `contracts-deploy.jsonl` / `contracts-deploy-summary.json`: 10 of 10 scenarios matched their expectations; peak scratch was 57.3 MiB.

| Scenario | Edit | verify | Executed / hits | Result |
| --- | --- | --- | --- | --- |
| baseline | none (cold) | pass | 10 / 0 | all three contracts hold |
| compatible_replicas | `replicaCount: 2 → 3` | pass | 2 / 8 | manifest changes, contract JSON identical: all three checks are **local hits** (cutoff) |
| compatible_extra_env | add `ORDERS_LOG_LEVEL` | pass | 5 / 5 | contract changes, checks rerun and pass |
| missing_required_env | drop `ORDERS_REGION` | **fail** | 5 / 5 | only `env_contract` fails: `required env ORDERS_REGION is not set on container podinfo` |
| recover_env | restore | pass | 0 / 10 | all hits: same contract digest as baseline |
| mismatched_port | `service.httpPort: 9898 → 8080` | **fail** | 5 / 5 | only `port_contract` fails (containerPort, `--port=8080`, Service targetPort `http` → 8080) |
| recover_port | restore | pass | 0 / 10 | all hits |
| omitted_release_asset | drop `features.yaml` from `tar_pkg` srcs | **fail** | 4 / 6 | only `asset_contract` fails: required asset and the Deployment's `--config-path`/`--config` reference are missing; render is a hit |
| recover_asset | restore | pass | 0 / 10 | all hits |
| unchanged_rerun | none | pass | 0 / 10 | all hits |

The [Linux arm64 replay](contracts-deploy-linux.jsonl) used the integrated
debug CLI in Docker. All ten verdicts, action states and cache counts
matched the macOS run.

## Run it

```sh
nix develop
python3 scripts/contracts-deploy/run.py \
  --jsonl docs/benchmarks/contracts-deploy.jsonl \
  --summary docs/benchmarks/contracts-deploy-summary.json
python3 -m unittest discover -s scripts/contracts-deploy -p 'test_*.py'   # offline, no Anneal
```

The runner uses a prebuilt Anneal (`target/debug/anneal` or `--anneal PATH`) and never builds it. It works in `target/contracts/deploy/` (store, toolchain cache and XDG cache are all redirected there), stops above 700 MiB, removes the directory at the end unless `--keep` is passed, and drops `ANNEAL_REMOTE*`, `*_TOKEN` and `KUBE*` variables from the child environment. Recorded output replaces local paths with `<repo>`, `<scratch>` and `<home>`.

## Limits

- On a cold store, Anneal's fixed-output fetches download the three pinned artifacts (about 17 MiB). Every other action runs sealed with network denied.
- The Helm toolchain is pinned for both measured platforms and Linux x86_64. The x86_64 pin is untested.
- The contract covers one container and the Service `http` port. It does not cover Secrets, which are referenced by name but not checked to exist, ConfigMap contents, probes, or other kinds of resource.
- The release asset check reads the `tar_pkg` output. It does not inspect the upstream container image, which is referenced by tag and never pulled.
