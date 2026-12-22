# Trace a possible edit

From [examples/api-client](../examples/api-client), run the following before
changing anything. The example works without a Git checkout or installed dependencies.

```sh
anneal impact api/schema.py
anneal impact web/client/item.mjs --json
```

The first command finds the Python schema, the Node generator and the web test.
The second starts at a generated file, even if it has never been written.
It points back to the client producer and its declared sources.

```text
api/schema.py
  //api:schema → //codegen:client → //web:app
                 codegen/item.json   web/client/
```

The web test also appears under required checks. The data dependencies
supply files. The separate `[[verify.required]]` policy says that the web
test must still be available when the schema is selected. A policy can
also require a compatibility test outside the dependency chain.

## Reading the result

- `affected` lists potentially selected targets, capabilities and one
  producer-to-consumer `chain` per target. `explicit_input` means that the
  target names this file directly. `via_explicit_input` includes consumers
  reached from those declarations. The shortest such chain takes priority.
  Workspace rules can also discover inputs during analysis.
- `generated_inputs` describes mapped destinations matching the queried path.
  `downstream_routes` lists other generated mappings between selected
  targets. Look for the source label, consumer, destination and optional
  refresh command. Implicit staging without a named destination is omitted.
- `required` lists policy checks for this selection. `native_checks` lists
  configured host checks. Discovery never executes either.
- Selection is conservative at package granularity. Siblings can be selected
  together. A path outside all packages triggers `workspace_wide` fallback
  with empty chains. With no targets, `configured` is false. Run `anneal audit`
  for possible missing integrations.

The query reads the current declarations. It predicts neither a cache miss
nor an actual output change. When a generator produces identical bytes,
downstream actions can reuse prior results. After editing, use `anneal plan`
to include other changes and historical graph edges, then `anneal verify`
to exercise the consumers. Use [`anneal setup --check`](materialize.md)
when native tools also read generated copies in the checkout.
