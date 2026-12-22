# GraphQL schema, operations and two generated clients

One SDL schema in `schema/src/` is validated and normalized with
[graphql-js](https://github.com/graphql/graphql-js) 16.9.0, pinned by
SHA-512 integrity in `tooling/package-lock.json` and installed once by
`//tooling:env`. Its `check` script fails if the installed version differs
from the lockfile pin. Lifecycle scripts never run.

```text
schema/src/*.graphql ──normalize──▶ //schema:contract (sorted SDL, no comments)
                                      │
            ┌─────────────────────────┴─────────────────────────┐
web/operations/profile.graphql                    admin/operations/orders.graphql
  //web:client   validate + generate client/        //admin:client
  //web:app      node --test profile.test.mjs       //admin:app   orders.test.mjs
```

`tooling/codegen.mjs` validates each package's queries and fragments against
the normalized schema and writes `client/index.mjs`. The client embeds only
the selected fields, their nullability, enum values and descriptions. A
schema edit that does not touch a consumer's selection reproduces its client
byte for byte, so Anneal reuses that consumer's test (early cutoff).

```sh
anneal verify --full     # 8 actions: fetch, install, pin check, normalize, 2 × generate, 2 × test
anneal setup             # writes ignored web/client/ and admin/client/
anneal setup --check
```

Try these edits in a standalone Git checkout of this directory:

| Edit | Result |
|---|---|
| Add a `#` comment or reorder fields in `schema.graphql` | Only `normalize` runs. Its output is identical, so both generators and tests are cache hits. |
| Add `"""Total in cents."""` to `Order.total` and a new `currency: String` field | Both generators run. The web client is unchanged and its test is reused. The admin client gains the description and its test runs. `setup --check` reports the admin client as stale. |
| Rename `User.email` to `emailAddress` | `//web:client` fails with `Cannot query field "email" on type "User"`. Its test is blocked. The admin client is unchanged and its test is reused. |
| Then change `email` to `email: emailAddress` in `web/operations/profile.graphql` | The web client and test pass. Nothing in admin re-runs. |
| Make `Order.status` nullable | Validation passes. The admin decoder test `orders decoder requires a status for every order` fails. The web test is reused. |

## Native parity (opt-in, trusted checkouts only)

`native.toml` declares a `[[verify.native]]` check that reruns the same
pipeline on the host with `tooling/node_modules` and compares every generated
byte with the materialized clients. Review `tooling/native.mjs` first. Host
checks inherit your environment and permissions.

```sh
(cd tooling && npm ci --ignore-scripts)
anneal setup
cat native.toml >> anneal.toml
anneal verify --with-native
```

The declaration is not in `anneal.toml` by default because a declared native
check that has not run marks ordinary `anneal verify` results incomplete.

`scripts/contracts-graphql/run.py` replays every edit above. The recorded
results are in [`docs/benchmarks/contracts-graphql.md`](../../docs/benchmarks/contracts-graphql.md).
