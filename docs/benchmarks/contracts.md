# Checking changes across languages

A useful starting point is a change that can pass the producer's own tests and
still break a consumer. Pick one real boundary in the repository. Declare
the source, pin the generator, route its output to the consumer and test
what the consumer actually does. Keep a released reader or real upgrade
fixture when existing installations must keep working.

## Try a change without building

From the repository root, with a current Anneal binary on PATH, try this
Protobuf example. Neither command downloads dependencies.

```sh
anneal --workspace-root examples/contracts-protobuf impact schema/orders.proto
anneal --workspace-root examples/contracts-protobuf impact rust/consumer/samples/current.bin
```

The first command leads from the current schema to a Python producer and a
Rust consumer built against the **released** schema. The second walks back
from the consumer's staged bytes to the Python producer. The old reader
matters here. After a field type change, the latest clients agreed with each
other while the released Python reader silently returned zero for the amount.

[`impact`](../impact.md) shows potential work. Actual execution depends on the
bytes that cross each boundary. In the GraphQL example a comment-only edit
stops at schema normalization. Changing the description of a field selected
only by the admin client reruns both generators. The web client's output
stays identical, so its test can be reused.

## Choose a working example

| Boundary | What to look for | Report |
| --- | --- | --- |
| [FastAPI to TypeScript](../../examples/contracts-openapi) | Export OpenAPI from the actual upstream app, regenerate the client and check the consuming frontend. | [OpenAPI](contracts-openapi.md) |
| [PostgreSQL to Python](../../examples/contracts-database) | Prepare SQL against a real catalog. Test both a new database and an upgrade containing legacy rows. | [Migrations](contracts-database.md) |
| [Tauri commands to TypeScript](../../examples/contracts-tauri) | Check Rust request and result shapes against a headless frontend. | [Desktop](contracts-tauri.md) |
| [Protobuf to Python and Rust](../../examples/contracts-protobuf) | Run old and new readers, test field numbers and decode real bytes across implementations. | [Wire compatibility](contracts-protobuf.md) |
| [Rust Wasm to Vite](../../examples/contracts-wasm) | Separate declaration changes from runtime changes, then exercise the production bundle. | [WebAssembly](contracts-wasm.md) |
| [Rust extension to Python](../../examples/contracts-native) | Verify which native binary Python imported and test with a stale installed copy present. | [PyO3](contracts-native.md) |
| [GraphQL to two clients](../../examples/contracts-graphql) | Validate operations and fragments, then catch response changes that pass validation. | [GraphQL](contracts-graphql.md) |
| [Application to Helm](../../examples/contracts-deploy) | Render the upstream chart locally and check required settings, ports and packaged files. No cluster is contacted. | [Deployment](contracts-deploy.md) |
| [Rust core to Swift and Kotlin](../../examples/contracts-mobile) | Generate both languages from one library and check the consumers across a signature change. | [Mobile](contracts-mobile.md) |

These are focused integrations. FastAPI uses an upstream application with
an adoption overlay. PyO3 uses an upstream mixed-language test package.
The deployment check uses an upstream chart with local application requirements.
Other examples combine pinned tools, local contracts and selected upstream
inputs. A host call does not establish that a packaged desktop or mobile
application works on a device.

## Run the Kotlin consumer on a host JVM

A [separate host check](../../scripts/contracts/kotlin.py) materializes the
UniFFI Kotlin source and native library from the same Rust build, compiles
the Android library's actual `WalletClient.kt` with Kotlin 2.3.21 and
runs it on the JVM with JNA 5.14.0. The [macOS arm64 result](contracts-kotlin.json)
covers a fee calculation, a Unicode receipt and a structured insufficient
balance error returned by Rust. Adding a required `urgent` argument fails
compilation at the old call site. Restoring the source restores the exact
binding digest and both runtime checks pass again. The recorded digests
match the managed mobile run in all three phases.

Run this opt-in check inside `nix develop`. It fetches a digest-pinned JNA
JAR from Maven Central and executes the generated code on the host.
The Android SDK, Gradle packaging and device behavior remain outside this check.

```sh
nix shell --inputs-from . nixpkgs#kotlin -c python3 -B scripts/contracts/kotlin.py
```

## Reproduce the checks

After building the CLI, run the offline graph checks for all nine examples.
Pass `--only graphql` to focus on one. The script creates disposable Git
checkouts, previews a source edit, checks the expected consumers and reverse
routes, then compares a real single-file edit's plan with that preview.
The FastAPI check uses a placeholder at the upstream path so it can run
offline. Live checks use the actual application.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command python3 -B scripts/contracts/check.py --anneal target/debug/anneal
```

The reports link to the live runners and record their platform and toolchain
requirements. Run those separately. Cold runs can download pinned dependencies
and native comparisons execute code on the host. Treat elapsed times as
observations from individual runs. For a smaller offline walkthrough, start
with [the API client example](../../examples/api-client).

## Apply it to a repository

1. Use `anneal audit` to identify integration hints. Confirm the real
   generator command and its inputs with the project owner.
2. Declare the producer and route generated files with `deps` or `data`.
   Give each downstream action only the outputs it needs. Opt into
   deterministic caching only when all relevant inputs are represented.
3. Add [required checks](../verify.md#require-a-graph-action) for consumers
   that must keep working. Include at least one incompatible edit and a
   repair. Confirm the failure comes from the expected check.
4. Keep generated files out of Git. Use [setup](../materialize.md) for
   editor copies and `anneal setup --check` to detect stale copies.
5. Check `anneal coverage --gaps` for missed inputs. In particular, adding
   a SQL migration without updating the list of inputs can leave both the
   bindings and test databases on the old schema.
