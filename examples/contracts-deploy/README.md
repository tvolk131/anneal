# contracts-deploy

Opt-in, local-only check that a Kubernetes deployment rendered from a pinned
upstream Helm chart (podinfo 6.7.1) still satisfies the app's requirements
(`app/requirements.json`) and the release archive (`release/`).

- `deploy/values.yaml`: the reviewed values overlay.
- `checks/summarize.py`: parses the `helm template` output with pinned PyYAML and writes a normalized contract.
- `checks/contract.py`: the `env`, `port` and `asset` checks.

Run it with `scripts/contracts-deploy/run.py` inside `nix develop`. Results are in
[docs/benchmarks/contracts-deploy.md](../../docs/benchmarks/contracts-deploy.md).
Nothing is deployed, and no cluster or credentials are used.
