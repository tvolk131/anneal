# field-distributed

This harness deploys a real authenticated anneal remote cache across 11
separate Linux containers on Docker internal bridge networks. It measures
hits, bytes and latency, and gates every output against a network-less
oracle. The design, isolation invariants, results, single-host limitation
and multi-host procedure are in
[docs/benchmarks/field-distributed.md](../../docs/benchmarks/field-distributed.md).

| File | Role |
| --- | --- |
| `field_distributed.py` | Host orchestrator: `run`, `replay`, `digest` and `cleanup` |
| `agent.py` | In-container role agent, called by `docker exec`. It reuses `scripts/bench-remote/bench_remote.py` for builds and output verification. |
| `gate.py` | Pure gate over evidence JSON, shared by live runs, replay and tests |
| `test_field_distributed.py` | Offline tests that need no Docker, network or anneal |

```sh
python3 -I -B scripts/field-distributed/test_field_distributed.py
python3 -B scripts/field-distributed/field_distributed.py replay docs/benchmarks/field-distributed.json
python3 -B scripts/field-distributed/field_distributed.py run --profile full --json-out docs/benchmarks/field-distributed.json
```
