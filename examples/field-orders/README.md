# Field: Python contract → generated JS client → JS consumer

`api/contract.py` declares `Order`, `LineItem` and the `Status` enum, and
writes `orders.json`. `codegen/generate.mjs` turns that file into strict
decoders in `client/orders.mjs`, covering nested lists, enums, integer
checks and unknown fields. `web/checkout.mjs` totals the orders it decodes.
Neither the contract nor the client is committed to Git.

```sh
anneal verify --full     # 4 consumer cases
anneal setup             # write web/client/ for editors
```

- Renaming `quantity` makes the consumer tests fail, while the generators
  still succeed.
- Adding `note: typing.Optional[str] = None` regenerates the client, and
  `anneal setup --check` reports the stale copy.
- A docstring-only edit re-runs the schema step, and the generator is a
  cache hit.

`scripts/field-generation/run.py` replays all of these.
