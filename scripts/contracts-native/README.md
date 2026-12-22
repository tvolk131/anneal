# scripts/contracts-native

Opt-in study runner and offline test suite for Anneal's Rust → PyO3/maturin →
Python native extension integration (`examples/contracts-native/`).

## Offline Tests

Zero network access, zero Anneal builds, zero external writes:

```bash
python3 -m unittest discover -s scripts/contracts-native -p 'test_*.py' -v
```

## Repeatable Opt-In Study Runner

Dry-run (prints plan, touches nothing):

```bash
python3 scripts/contracts-native/run_study.py
```

Execute the full vertical slice (uses prebuilt `target/debug/anneal` via
`nix develop`, keeps all scratch/caches inside `target/contracts/native/run`
under the `1.6 GiB` cap, and cleans up scratch automatically):

```bash
nix develop --command python3 scripts/contracts-native/run_study.py --run --write-docs
```
