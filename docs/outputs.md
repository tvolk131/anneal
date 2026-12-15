# From a BUILD declaration to a release file

## Look up the rule offline

```sh
anneal rules
anneal rules python_workspace --examples
anneal rules genrule --json
anneal config paths
```

The list covers the built-ins in this executable. Select a kind for its
attributes, types, required fields, defaults, tools and outputs. Add
`--examples` for sample BUILD syntax. The examples assume their input files
and toolchains are present. These commands work outside a workspace and
with malformed project settings. The version 1 JSON response for `rules`
contains a `rules` array. Selecting one rule includes its example in JSON.
See [developer settings](settings.md) for file precedence and effective values.

## Inspect the selected output

Try these commands from [the polyglot example](../examples/polyglot).

```sh
anneal verify --full
anneal outputs //web:web
anneal inspect //api:ts_types api-types.ts --text
anneal inspect //release:bundle --files
anneal inspect //release:image --json
# Edit a web source, then rebuild.
anneal build //release:bundle
anneal diff //release:bundle --against previous
```

`outputs` lists generated paths, kinds and SHA-256 digests from the last
successful build of that exact label. File sizes are in bytes. For trees
the digest represents the manifest. Use `inspect` for the sum of file sizes.
Source-only providers have no generated output record.

`inspect` lists members of directory trees, wheels, ZIPs, tar and gzip tar
archives. It reads OCI image layout archives at the outer tar level.
It never unpacks a file into the checkout or follows archive symlinks.
Human output previews 20 members per output. Use `--files` for all members.
Select a logical output path after the label to narrow the result. For a single
regular UTF-8 file up to 1 MiB, `--text` prints its contents or returns
`output` metadata and a `text` string in JSON. Binary data and terminal
control sequences are rejected. The default JSON `outputs` array includes
the full `files` list when inspecting. ZIP input is limited to 256 MiB, with additional entry
and expansion limits. Unsupported or malformed archives can still be
listed with `outputs`.

`diff` compares the two most recent successful builds of that label, including
cache hits. Rebuilding identical bytes twice gives an empty diff. JSON
`changes` rows identify the `output`, optional `member`, change kind
(`added`, `removed`, `changed`), `before`, `after` and signed `bytes_delta`.
Top-level archive deltas count packaged bytes and member deltas count
uncompressed bytes. Avoid adding the two together. A repack can change the
archive digest while all listed member contents stay the same.

Single-target builds, pattern builds and verification build steps record
the requested outputs and complete generated default outputs of built
dependencies. Pruned actions do not create records. A failing test can
coexist with a successful build.
The records live under `.anneal/local/outputs-v1/` and do not pin artifact
data. Use the same store when inspecting. If garbage collection removed a
required blob, rebuild the corresponding revision. These commands do not
start a build, fetch missing data or check whether sources changed since
the build. For verification freshness see [status](verify.md).

## Export an independent copy

```sh
anneal build //release:bundle --out release.tar.gz
```

Select exactly one generated file or executable. Quote bracketed selectors
in the shell. Anneal creates missing parent directories and refuses to replace
an existing file or symlink. You can edit the exported copy independently.
