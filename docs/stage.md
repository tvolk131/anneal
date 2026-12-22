# Stage Cargo, npm and pnpm manifests

Use `anneal stage` when a generated file determines what a workspace contains or
which dependencies its native tool must resolve. Run the producer first, then
start a separate build. The second command reads the exported files as ordinary
sources during analysis. Native tools and editors can read the same files.

## Cargo example

Suppose `app/` contains `src/lib.rs`, a manifest template `Cargo.toml.in` and a
matching `Cargo.lock.in`. Put these independent targets in `app/BUILD`.

```python
genrule(
    name = "manifests",
    srcs = ["Cargo.toml.in", "Cargo.lock.in"],
    outs = ["Cargo.toml", "Cargo.lock"],
    cmd = "cat Cargo.toml.in > Cargo.toml && cat Cargo.lock.in > Cargo.lock",
    deterministic = True,
)

cargo_workspace(name = "app")
```

Run both commands from the workspace root.

```sh
anneal stage //app:manifests
anneal build //app:app
```

To type-check the staged workspace, use `anneal check //app:app` after staging.
This runs Cargo. The separate `anneal stage //app:manifests --check` command
checks whether the generated files are current.

For an existing source manifest with only a generated lockfile, declare just
`Cargo.lock` in `outs` and adjust the generator accordingly. The producer supplies
the lockfile bytes. Stage does not resolve dependencies or relax Cargo's locked
build requirements.

## pnpm example

With matching templates in `web/`, this `web/BUILD` stages the inputs needed for
a frozen install. The package must define a `build` script that writes `dist/`.

```python
genrule(
    name = "manifests",
    srcs = ["package.json.in", "pnpm-lock.yaml.in"],
    outs = ["package.json", "pnpm-lock.yaml"],
    cmd = "cat package.json.in > package.json && cat pnpm-lock.yaml.in > pnpm-lock.yaml",
    deterministic = True,
)

pnpm_workspace(
    name = "web",
    scripts = {"build": {"kind": "build", "output_dirs": ["dist"]}},
)
```

```sh
anneal stage //web:manifests
anneal build //web:web
```

Paths are relative to the producer's package. A producer can also export
`pnpm-workspace.yaml` and member manifests such as `packages/ui/package.json`.
Use a dedicated producer whose selected outputs are all generated regular
files named `Cargo.toml`, `Cargo.lock`, `package.json`, `package-lock.json`, `pnpm-workspace.yaml` or
`pnpm-lock.yaml`.

## Keeping the files current

- Run stage on a clean checkout and after changing the generator, its inputs
  or its configuration. A normal build reads whatever is on disk. It never
  refreshes staged files implicitly.
- Run `anneal stage //app:manifests --check` to execute or reuse the producer
  and compare against the working tree without writing destinations or updating
  ownership. It exits 1 for missing, edited, outdated or obsolete outputs.
- Keep the producer independent of the workspace that needs the files. Do not
  route the producer into that workspace through `data`. That would put both
  sides in one analysis and could make a generated output shadow a source.
  Use `anneal materialize` for routed inputs that only need to exist at execution
  time or in an editor.

Gitignore staged destinations. Stage writes read-only files and preserves
unchanged timestamps. It refuses tracked files, existing unowned files, manual
edits, symlinks and paths owned by another producer or by materialize. Save any
edits elsewhere before removing a conflicting file and rerunning stage. When
a producer drops an output, staging it again prunes the old copy only if its
recorded content is intact. Ownership is local to the checkout. Ordinary
`anneal materialize --clean` leaves staged files alone.
