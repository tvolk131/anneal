# Field: Node contract → Python generator → Python consumer

`contract/ledger.mjs` writes `ledger.json`. `pygen/generate.py` emits a
frozen-dataclass package, `ledger_client`, with a strict `decode_entry`.
`books/balance.py` computes signed account balances, and `unittest` covers
the behavior.

```sh
anneal verify --full     # 4 unittest cases
anneal setup             # write books/ledger_client/ for editors
```

- Changing `amount_cents` to `"string"` makes the consumer tests fail.
- Adding an optional `reference` field passes, and `anneal setup --check`
  reports the stale copy.
- A comment-only edit re-runs the Node build, and the Python generator is a
  cache hit.
