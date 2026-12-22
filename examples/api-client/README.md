# One model, two languages

The Python model in `api/schema.py` defines a public item. Python exports
its field names and types as JSON. A Node script reads that output and
generates a directory containing a JavaScript decoder. The web test uses
the decoder to accept a valid item and reject an invalid one. Neither the
schema nor the generated client is in Git.

Use the Anneal development shell with Python, uv, Node and npm available.
The packages in this example have no external dependencies.

```sh
anneal verify --full
anneal setup
anneal setup --check
```

In a standalone Git checkout of this directory, change `title: str` to
`title: int` and run `anneal verify`. The downstream test fails even if
the editor copy still accepts strings. Restore the field type, then run
`anneal verify --full` to verify the repaired graph on a clean checkout.

The dependency edges already select the web test. The explicit requirement
in `anneal.toml` records that this test must continue to exist when the
schema is affected. Remove the test declaration and run `anneal plan` to
see the configuration error.

## Reading the audit

`anneal audit` may suggest adding `[[materialize]]` for
`//codegen:client`. The generator reads `item.json` only inside Anneal,
so this example leaves the schema in the build graph. Only the web
editor needs a checkout copy of the decoder. If you also run the
generator directly with Node, ignore `/codegen/item.json` and add a
second `[[materialize]]` entry targeting `//codegen:client`.
