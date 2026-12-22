# Field: Python contract → Node generator → Rust consumer

`schema/readings.py` writes `readings.json`. `rustgen/generate.mjs` emits
`generated/readings.rs`, a Rust struct with a strict `key=value;...` parser.
The `monitor` crate includes that file and averages the readings from
healthy sensors.

```sh
anneal verify --full     # 4 Rust unit tests
anneal setup             # write monitor/generated/ for rust-analyzer
```

- Retyping `celsius_milli` to `str` breaks the build of the consumer crate.
- Adding an optional `unit` field adds an `Option<String>` member, and the
  consumer keeps compiling.
- A docstring-only edit leaves every cargo action a cache hit.
