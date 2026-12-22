# Backward Compatibility Tests

Anneal ships a drop-in kit of Starlark test macros for backward
compatibility. The consumer owns each test. A test compares exactly two
inputs, `previous` and `current`, plus optional probes that the consumer
recorded. Producers never keep reverse lists of their consumers. A change
that breaks a consumer fails that consumer's test, with a stable diagnostic
code that names the cause.

| Kit | Macro | Inputs | Behavioral probe |
| --- | --- | --- | --- |
| OpenAPI 3.0 / 3.1 (JSON) | `openapi_compat_test` | two OpenAPI documents | Recorded old-client requests replayed in-process against the previous and the current WSGI app |
| JSON Schema (subset) | `json_schema_compat_test` | two schema documents | Generated witness instances and recorded payloads, cross-validated between versions |
| CLI | `cli_compat_test` | two executables | Recorded invocations run against both versions. Exit codes and stdout are compared |
| Protobuf | `protobuf_compat_test` | two `FileDescriptorSet`s | Populated messages round-tripped through the official runtime, old writer to new reader and back |
| PostgreSQL migrations | `migration_compat_test` | two migration trees | Seeded data upgraded in place; recorded old-client queries replayed before and after |
| Native C ABI | `abi_compat_test` | two shared libraries + headers | An old client binary run against the new library, and recompiled against the new headers |
| Generated Python SDK | `sdk_compat_test` | two import environments | A recorded old-client program run in both |
| Config formats | `config_compat_test` | two config schemas | Deployed configs validated, and checked by the real binary |

Sources: [`stdlib/compatibility/`](../stdlib/compatibility/) has the macros
(`compat.bzl`), the engine (`compat.py`, standard-library Python) and the
offline tests. The working example is in
[`examples/compatibility/`](../examples/compatibility/). Live results are in
[`benchmarks/next-compatibility.md`](benchmarks/next-compatibility.md). The
released-artifact kits (last four rows) are described in
[Released Artifacts](#released-artifacts-databases-native-abi-sdks-and-configs).

The [standard contracts library](standard-contracts.md) also exports
`openapi_compat_test`. Its lightweight check takes `spec`, `baseline` and
`allow`. Use the macro from `compat.bzl` below for `previous`, `current`
and recorded client requests. Each check has its own set of finding codes
and waivers.

## Adopt the Kit

1. Copy the kit into your workspace. `load()` resolves only paths inside the
   workspace, so the kit is vendored:

   ```sh
   mkdir -p compat
   cp stdlib/compatibility/{BUILD,compat.bzl,compat.py,surfaces.py} compat/
   ```

   If you put it somewhere other than `//compat`, pass `kit = "//your/pkg"`
   to every macro.
2. Keep the previous contract as a target that provides one file. Use a
   `filegroup` over a committed release snapshot, or an `http_file` of a
   pinned upstream release. Build the current contract the way the
   producer does, for example with a `genrule` that renders the generated
   OpenAPI document.
3. Add a test. Labels must be absolute, because macros cannot discover their
   own package:

   ```python
   load("//compat:compat.bzl", "openapi_compat_test")

   openapi_compat_test(
       name = "compat",
       previous = "//openapi:released_v1_spec",
       current = "//openapi:spec",
       probes = "//openapi:recorded",          # optional live replay
       previous_app = "//openapi:released_v1_app",
       current_app = "//openapi:app",
   )
   ```

4. Run `anneal test //openapi:compat`, or let `anneal verify` select the test
   when an input changes.

Each test is a `command_test` with the `python` toolchain. It is
`deterministic = True` by default, so an unchanged pair of inputs is a cache
hit. A repair that restores earlier inputs reuses the earlier passing result.

## Results and Exit Codes

The engine prints TAP version 13. Each finding has a YAML block with `code`,
`where` and `error`. Anneal turns these into structured diagnostics
(`anneal test --json` → `actions[].diagnostics[].code`) and failed cases.

| Exit | Status | Meaning |
| ---: | --- | --- |
| 0 | `compatible` | No break found |
| 0 | `expected_break` | With `expect_break`: broken for exactly the listed causes |
| 1 | `incompatible` | At least one break |
| 1 | `wrong_cause` / `unexpectedly_compatible` | With `expect_break`: an extra cause, a missing cause, or no break at all |
| 2 | `unsupported` | Input is outside the supported subset, or a probe is invalid. Never a pass |

Codes are `<kit>.<code>` (for example `openapi.response.property_removed`).
`where` is stable: an operation plus an instance path
(`GET /items/{item_id} response 200 application/json $.description`), a
fully qualified protobuf field, or a CLI case name. Array indices are
written as `[]`, so the same cause keeps the same `where`.
`--report FILE` writes the full JSON report when you run the engine directly.

### Expected Breaks

Use `expect_break = ["code[@where]", ...]` (glob patterns) to keep a
deliberate, documented incompatibility under test. One example is "0.9
clients lose the history endpoint". The test passes only if all of these
hold:

- the versions are incompatible;
- every expected rule matches at least one break;
- every break matches an expected rule;
- no input is unsupported.

An unrelated new break fails the test with `wrong_cause`. Repairing the
expected cause fails it with `compat.expected_break_missing`. An expected
failure therefore passes only for its intended cause.

### Accepted Breaks

`accept = ["code[@where]", ...]` waives intentional breaks for the current
pair. An `accept` rule that matches nothing fails with `compat.stale_accept`,
so waivers cannot outlive the change they excused. A test may use
`expect_break` or `accept`, not both.

## What Each Kit Checks

### JSON Schema Kit

Data flows from a writer to a reader. Compatibility means every value the
writer may produce is accepted by the reader:

- `backward`: previous writer, current reader (stored or old events are
  still readable).
- `forward`: current writer, previous reader (old consumers still read new
  data). This direction also flags `property_removed` when a declared
  optional property disappears. Typed readers generated from the previous
  schema lose that property.
- `full` (default): both directions.

The engine builds **witnesses**: instances valid under the writer schema
that exercise every enum value, union branch, optional property, extra
property, numeric and length bound, and nested `$ref`. It validates each
witness against the reader schema. Every reported break comes with the
concrete counterexample in `witness`. A witness is checked against its own
schema before use, so a reported break is never a false positive caused by
a bad witness. Recorded payloads (`previous_samples`, `current_samples`)
join the witnesses. A recorded payload that is invalid under its own version
is rejected as `probe_invalid` (exit 2).

Codes are `jsonschema.<direction>.<kind>`. Kinds: `type_mismatch`,
`enum_mismatch`, `const_mismatch`, `missing_required`,
`additional_property_rejected`, `string_too_short`, `string_too_long`,
`pattern_mismatch`, `below_minimum`, `above_maximum`, `not_multiple_of`,
`too_few_items`, `too_many_items`, `duplicate_items`, `too_few_properties`,
`too_many_properties`, `no_branch_matched`, `multiple_branches_matched`,
`property_removed`. `format` changes are warnings (`format_changed`).

**Supported subset.** Supported keywords: `type` (including lists), `enum`,
`const`, `properties`, `required`, `additionalProperties` (boolean or
schema), schema-form `items`, `minItems`/`maxItems`, `uniqueItems`, numeric
bounds (Draft 4 boolean and 2020-12 numeric `exclusive*`), `multipleOf`,
`minLength`/`maxLength`, `pattern`, `format` (annotation only), `nullable`
(OpenAPI 3.0), `anyOf`/`oneOf`/`allOf`, `minProperties`/`maxProperties`,
local `#/...` `$ref`, and boolean schemas. The kit ignores annotations and
`x-*` keys. Anything else (`if`/`then`/`else`, `not`, `patternProperties`,
`dependentRequired`, `prefixItems`, tuple `items`, `unevaluated*`, remote or
anchor `$ref`, unknown `$schema`, YAML input) exits 2 with
`unsupported_keyword`, `unsupported_ref`, `unsupported_dialect` or
`unsupported_format`. If the kit cannot build a value valid under the writer
schema (often an unusual `pattern`), it reports `witness_unavailable` (exit
2). Add `examples` to that schema to fix it.

### OpenAPI Kit

The OpenAPI kit treats clients built from `previous` as the consumers:

- **Operations**: `operation_removed`. Path templates match by shape, so
  renaming a path parameter is not a removal.
- **Requests**, previous client to current server:
  `request.parameter_added_required`, `request.parameter_became_required`,
  `request.body_became_required`, `request.media_type_removed`, and every
  JSON Schema kind for parameter and body schemas (`request.<kind>`).
  Removing a parameter is a warning.
- **Responses**, current server to previous client:
  `response.success_status_added` (a new 2xx without a `default`),
  `response.media_type_changed`, `response.<kind>`, and
  `response.property_removed`. A removed status is a warning.
- **Security**: `security_added` when an unauthenticated operation now needs
  credentials. Other changes are a `security_changed` warning.
- **Live replay** (`probes`, `previous_app`, `current_app`): each recorded
  exchange `{name, method, path, query, headers, body, expect_status,
  invalid_request}` runs in-process against both WSGI apps. The engine
  imports each app and calls it. There is no socket or network. The
  previous app must answer as the recording says, with a status and body
  the previous spec describes. Otherwise the probe is invalid (exit 2). The
  current app must then return a status of the same class (the exact status
  for 2xx), and a body that validates against the previous spec. It must
  keep every key the previous app returned (`live.property_missing`, which
  is recursive) and conform to its own current spec
  (`live.current_spec_drift`). Other codes: `live.status_changed`,
  `live.status_undocumented`, `live.media_type_changed`, `live.app_error`,
  and `live.<kind>`. Use `invalid_request: true` to record deliberate
  error-path requests.

**Supported subset.** OpenAPI 3.0.x and 3.1.x in JSON, with local `$ref`
for schemas, parameters, request bodies and responses. JSON-family media
types (`application/json`, `application/*+json`), plus form and multipart
bodies, which are validated as their object schema. Other media types are
checked by presence only, and exit 2 if both versions declare a schema.
Exit 2: Swagger 2.0, YAML, `webhooks`, `callbacks`, path-item `$ref`,
parameter `content`, non-default `jsonSchemaDialect`, and any
unknown key in the document, a path item, an operation or a parameter.
Live replay supports single-module WSGI apps that expose `app`. ASGI and
apps that need network services are not supported.

### CLI Kit

`cases` is `{"interpreter"?, "timeout_seconds"?, "cases": [...]}`. Each case
can set `name`, `argv`, `stdin`, `env`, `stdout`, `expect_exit` and `exit`.
Both executables are copied once into a private directory. Each case runs
both versions, each in its own empty working directory, with `LC_ALL=C` and
`TZ=UTC`. Stdout modes:

- `exact` (default): reports `stdout_changed` with the first differing line.
- `json_superset`: every field and array element of the previous output must
  still exist with the same type and value. New fields are allowed. Codes:
  `json_field_removed`, `json_type_changed`, `json_value_changed`,
  `json_items_missing`, `json_invalid`.
- `lines_superset`: reports `stdout_line_missing`.
- `ignore`

Exit codes must match unless the case sets `"exit": "any"`
(`exit_changed`). The engine also reports `crashed`, `timeout` and
`not_executable`. The previous executable must satisfy `expect_exit` and
must not crash or time out. Otherwise the case is `probe_invalid` (exit 2),
so a wrong recording cannot pass. An unknown case key or stdout mode also
exits 2.

### Protobuf Kit

The Protobuf kit reads `FileDescriptorSet`s built by a pinned `protoc`
(`protobuf_descriptor_set`). It loads them into the official Python
runtime, which you pass as a pinned tree in `runtime`.

- **Static rules**: `message_removed`, `field_removed_unreserved`
  (reserved removals are warnings), `field_wire_type_changed`,
  `field_message_type_changed`, `field_enum_type_changed`,
  `field_cardinality_changed`, `field_oneof_changed`, `required_field_added`,
  `enum_removed`, `enum_value_removed`, `method_removed`,
  `method_signature_changed` and `method_streaming_changed`. With
  `rules = "wire_json"` (the default), `field_renamed` and
  `enum_value_renamed` are also breaks, because ProtoJSON and text clients
  break. With `rules = "wire"` they are warnings. A same-encoding type change
  (`int32` to `int64`) is a `field_type_changed` warning; the round trip
  decides whether values survive.
- **Wire round trips**, for every message present in both versions: the
  engine fills a message with distinct non-default values. 64-bit fields get
  values above 2³², and each oneof member is tried in turn. It serializes the
  message with the writer schema and parses it with the reader schema, in
  both directions. Codes: `<dir>.wire_decode_failed`,
  `<dir>.wire_value_mismatch` (same field number, different value),
  `<dir>.wire_value_lost` (same field name, renumbered),
  `<dir>.unknown_field_dropped`. These catch `int32` truncation, closed
  proto2 enums that drop new values, and `sint`/`int` zigzag mixups.

**Supported subset.** `proto2` and `proto3`, maps, oneofs, nested types,
services and imported well-known types. Exit 2: editions, extensions,
groups, an empty or unparsable descriptor set, or a missing runtime.

## Released Artifacts: Databases, Native ABI, SDKs and Configs

The second engine, `surfaces.py`, covers released artifacts that are not
documents: a database that already holds data, a shared library that old
binaries load, a generated SDK that old programs import, and a config file
that a deployment already runs. It shares the TAP report, `expect_break` /
`accept` rules and exit codes above. Copy it with the rest of the kit
(`surfaces.py` next to `compat.py`).

| Kit | Macro | Previous / current | Old-client evidence | Toolchains |
| --- | --- | --- | --- | --- |
| Migrations | `migration_compat_test` | Released and current PostgreSQL migration trees (Prisma `*/migration.sql`, golang-migrate `*.up.sql`, flat `*.sql`, or a `{label: "dir/migration.sql"}` dict of pinned files) | `seed` rows loaded into the previous schema; `probes` (recorded SQL with parameters) replayed before and after | `postgres` + a `service` |
| Native ABI | `abi_compat_test` | Two shared libraries (ELF or Mach-O) and their header trees | A `client` built against the previous release and run, unchanged, against the current one; also recompiled against the current headers | `rust` (C compiler) |
| Generated SDK | `sdk_compat_test` | Two Python import environments (generated SDK plus runtime: wheels, `http_archive`s or `protobuf_python_sdk` output) | A recorded `client` program and `cases` run in both environments | `python` |
| Config format | `config_compat_test` | Two schemas (JSON Schema subset) for `json`, `toml`, `ini` or `pgconf` | Deployed `configs` validated against both; optional real-binary `check_cmd`; `migrated` configs for the new release | `python` (+ the binary's toolchain) |

Build helpers: `protobuf_python_sdk` runs pinned protoc over a proto tree to
make a generated SDK, and `c_shared_library` builds a release source tree
into a shared library with a fixed SONAME / install name (`@rpath` on
macOS), so the old client loads the new library by the same name.

### Migration Kit

```python
migration_compat_test(
    name = "v2_9_to_v2_13",
    previous = V2_9,                       # released migrations (pinned)
    current = V2_13,
    server = "//database/umami:pg",        # service(preset = "postgres")
    seed = "//database/umami:seed_v2_9",   # rows an existing deployment holds
    probes = "//database/umami:probes_v2_9",
    expect_break = ["migration.table_removed@public.team_website", ...],
)
```

The engine applies the previous migrations to a scratch database, loads the
seed, records every probe, then applies only the migrations that are new in
`current`, and compares. It also installs `current` from scratch
(`fresh_install = True`) and compares that catalog with the upgraded one.

- Schema: `table_removed`, `view_removed`, `column_removed`,
  `column_renamed` (same attribute number, new name), `column_type_changed`,
  `column_added_not_null` (no default), `column_became_not_null`,
  `default_removed`, `enum_value_removed`, `enum_removed`,
  `function_removed`, `constraint_added` (warning), `index_removed`
  (warning, only while its table exists).
- Data: `rows_lost`, `data_changed` (per table fingerprints over the
  columns that survive), `rows_added` (warning).
- History: `migration_removed`, `migration_edited` (a released file's
  content changed), `migration_out_of_order`, `migration_failed`,
  `fresh_install_failed`, `schema_drift` (fresh install differs from the
  upgrade path).
- Probes: `probe_failed` (the old query errors), `columns_removed`,
  `columns_changed`, `rows_changed`, `rowcount_changed`; `rows` is
  `exact`, `superset`, `count` or `ignore`.
- Exit 2: code migrations (`.py`, `.go`, `.ts`, ...), mixed layouts,
  duplicate names, non-UTF-8 or templated SQL (`template_unrendered`), a
  released migration that does not apply (`baseline_failed`), seed rows the
  previous schema rejects (`seed_failed`), a probe that already fails on the
  previous release, or no reachable server (`server_missing`).

The test uses a `service`, so it is never cached. Without `server` the
engine starts a private `initdb` cluster from the `postgres` toolchain.

### Native ABI Kit

`spec` is JSON: `headers` (the public headers to compile), `types` (struct
name to the fields the client uses), `constants`, `symbols` (optional,
otherwise the client's undefined symbols), `cflags`, `ldflags` and `cases`
(argv runs of the old client, as in the CLI kit).

- Linking: `symbol_removed` (the old client imports it), `export_removed`
  (warning, unused by the client), `soname_changed`.
- Layout, compiled against both header sets with the pinned compiler:
  `layout_size_changed`, `layout_align_changed`, `layout_offset_changed`,
  `layout_field_size_changed`, `constant_changed`, and
  `declaration_missing` when a named type, field or constant is gone.
- Source: `source_incompatible` (the old client no longer compiles
  against the current headers), `source_deprecated` (warning).
- Runtime: the client binary linked against the previous library runs
  against the current one: `runtime.load_failed`, `runtime.exit_changed`,
  `runtime.stdout_changed`.
- Exit 2: C++ (`language`), static archives, formats other than ELF and
  Mach-O, mixed formats, missing headers, or a client that does not build
  against the previous release.

### Generated SDK Kit

`previous` and `current` are lists of import roots (labels, or
`{label: "subdir"}`), joined into `PYTHONPATH` in isolated mode. `modules`
names the public modules.

- Surface, from introspection in each environment: `symbol_removed`,
  `kind_changed`, `parameter_removed`, `parameter_renamed`,
  `parameter_added_required`, `parameter_default_removed`,
  `method_removed`, `field_removed`, `enum_member_removed`,
  `enum_value_changed`; for protobuf messages `field_renumbered`,
  `field_type_changed`, `field_cardinality_changed`.
- Import: `import_failed`; `requirement_unsatisfied` (warning: a
  dist-info `Requires-Dist` the other root does not satisfy).
- Runtime: the recorded client in both environments:
  `runtime.exception`, `runtime.exit_changed`, `runtime.stdout_changed`,
  `runtime.json_value_changed` (`json_superset` mode).
- Exit 2: a module that does not import in the previous environment,
  cases without a client, or introspection that crashes.

### Config Format Kit

`previous` and `current` are schemas (JSON Schema subset; for
PostgreSQL, `config/postgres/pg_schema.py` in the example derives them from
the shipped `postgresql.conf.sample` and from `postgres
--describe-config`). `static = True` compares keys only.

- Keys: `key_removed` (rejected by `additionalProperties: false`),
  `key_ignored` (warning), `key_required`, `key_deprecated` (warning), and
  the JSON Schema value rules for each kept key.
- Deployed configs: `recorded.*` validation errors against the current
  schema, for example `recorded.additional_property_rejected`.
- Real binary: `check_cmd` (with `{config}`, `{tools}`, `{root}`) runs on
  each deployed config: `runtime_rejected`.
- Migration: `migrated.*` schema errors, `migrated.runtime_rejected`,
  `migrated.setting_dropped`, and the warnings `migrated.unmatched` and
  `migrated.setting_changed`.
- Exit 2: unreadable or malformed files, TOML on Python < 3.11,
  `include` / `include_dir` / `include_if_exists` in `postgresql.conf`
  (`unsupported_directive`), or a deployed config the previous release
  already rejects.

Single-file targets land at the destination path itself, so the macros
take `{label: "name"}` for `configs`, `migrated` and `tools` when the file
name matters. Wherever the engine expects one file it unwraps a directory
holding exactly one file, and otherwise fails closed with
`input_ambiguous`.

### Real Releases and Fixtures

[`examples/outcome-compatibility/`](../examples/outcome-compatibility/)
tests published releases, pinned by sha256: Umami v2.9.0 → v2.13.0 →
v2.15.0 migrations, zlib 1.2.11 ↔ 1.3.1, googleapis-common-protos 1.56.4 →
1.76.0 with protobuf 3.20.3 → 7.34.1 (and a protoc 34.1 regeneration), and
the PostgreSQL 12.22 → 16 `postgresql.conf`. Every `BUILD` header says
whether it tests REAL RELEASES or a FIXTURE SIMULATION. The four fixtures
(ledger, libmeter, billing, relay) are the subjects of the break / repair
loop. `scripts/outcome-compatibility/run.py` runs the study with a native
oracle that does not use Anneal, and `replay.py` re-verifies the recorded
evidence offline. Results:
[`benchmarks/outcome-compatibility.md`](benchmarks/outcome-compatibility.md).

## Limitations

- **Coverage.** Witnesses search systematically, but they are not a proof
  of subset inclusion. A `pattern` tightening that the kit's sample strings
  do not trigger goes unreported. Recorded samples and `examples` close that
  gap. When a node would produce more than 512 witnesses, the kit caps the
  list and reports a `witnesses_truncated` warning.
- **Semantics.** The kits check contracts and observed behavior, not
  meaning. A field that keeps its type but changes its unit is invisible
  unless a recorded probe pins the value. The CLI `exact` and
  `json_superset` modes, and OpenAPI live replay with `property_missing`,
  are how to pin values.
- **Inputs.** JSON only, with no YAML parser in the standard library.
  OpenAPI live replay supports in-process WSGI only. CLI cases cannot
  reach the network, and inherit the sandbox's file and environment rules.
- **Placement.** Macros need absolute labels, and the kit is vendored per
  workspace. There is no shared `@anneal//` load path.
- **Caching.** `deterministic = True` assumes the compared executables and
  apps are deterministic. Pass `deterministic = False` for CLIs that read the
  clock or randomness.
- **Protobuf pins.** The example's `tools/BUILD` pins protoc for macOS arm64.
  `scripts/next-compatibility/run.py` swaps in the published digest for
  macOS x86_64 and Linux.
- **Released artifacts.** Migrations: PostgreSQL only, SQL migrations only.
  Seeds and probes are the consumer's sample, not production data, so a
  break that only real rows trigger goes unseen. ABI: C only, and layout is
  checked for the fields the spec names. SDK: Python only, and the surface
  comes from introspection, not type stubs. Configs: the schema is only as
  complete as its source; `check_cmd` is the authority when a real binary
  exists.
