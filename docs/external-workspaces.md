# Build a pinned repository as a workspace

A language rule can take its package files from another target. This lets a
project build an upstream dependency with a reviewed lockfile, apply a local
fix, or test a particular revision without cloning it into the checkout.

The [pinned search example](../examples/pinned-search/BUILD.anneal) uses
the commit behind `aho-corasick` 1.1.3. It keeps the upstream library and
tests intact. Two local files supply a Cargo lockfile and a small Unix socket
server that calls the library.

```python
github_repository(
    name = "upstream",
    repo = "BurntSushi/aho-corasick",
    rev = "56256dca1bcd2365fd1dc987c1c06195429a2e2c",
    sha256 = "b63614acd239e11a4524b3ac5520ef0a3778c382540470b74a5e8364a969f9fe",
)

overlay_tree(
    name = "sources",
    src = "//:upstream",
    files = {"Cargo.lock": "search.lock", "src/bin/search.rs": "search.rs"},
)

cargo_workspace(
    name = "search",
    src = "//:sources",
    exclude = ["benchmarks", "aho-corasick-debug", "fuzz"],
)

service(
    name = "matcher",
    executable = "//:search[bin:search]",
    readiness = {"kind": "unix_socket"},
)

command_test(
    name = "integration",
    services = ["//:matcher"],
    srcs = ["check.py"],
    toolchains = ["python"],
    cmd = "python3 -I check.py",
)
```

From the Anneal checkout, build the CLI and try the example.

```sh
nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop --command target/debug/anneal --workspace-root examples/pinned-search verify --full
nix develop --command target/debug/anneal --workspace-root examples/pinned-search test //:integration
```

The first run needs network access for the pinned archives. Later runs can
reuse verified inputs and compiled outputs from the same store. The service
and test run afresh. The server binds `ANNEAL_SERVICE_SOCK`. The client opens
`ANNEAL_SERVICE_MATCHER_SOCK` and checks three requests, including an empty
line. Try changing a pattern in `search.rs` and repeating the focused test.

## What the source label means

* `cargo_workspace`, `npm_workspace`, `pnpm_workspace`, and `python_workspace`
  accept `src`. Omit it for a local package. Use `subdir = "services/api"` to
  choose a directory inside the tree. The directory must be relative, with
  no empty, dot, or parent components.
* Use a [repository archive](repositories.md), `http_archive`, or a chain of
  [tree transformations](source-trees.md). Use `subtree` to select a directory
  before applying a patch. Patch names and overlay inputs are local to the
  declaring BUILD package. The overlay map goes from destination to local file.
* Language inputs, lockfiles, excludes, and Python's required `srcs` are
  relative to the selected tree. Cargo requires a lockfile there. Python can
  also reuse a declared `venv`, and npm can reuse explicit `node_modules`.
  A missing upstream file never falls back to the local package.
* Toolchains, policy, and target definitions come from the calling workspace.
  Anneal does not load BUILD files or configuration from inside the archive.
  Language tools still read their own project configuration and can run
  upstream code during a build. Review pins and toolchains accordingly.

## Preparation and caching

Reading the external manifests is necessary to discover the action graph.
During analysis of a requested workspace, Anneal validates the whole source
chain, prepares the archive and transformations with the normal executor,
then reads immutable file digests from the content store. An arbitrary
`genrule` cannot provide this early input. A cold request can therefore fetch
pinned content before compilation. Source preparation is separate from the
executed action counts for a focused language target. Requesting an archive or
transformation directly also exposes its own actions and output tree.

Only the selected files enter language actions. An identical file has the same
digest across revisions. A changed pin, patch, or overlay is reflected in the
next analysis. No upstream files are written to the checkout, and generated
data routed into an external workspace has no local materialization path.
The current projection accepts regular files and directories. It rejects
symlinks in the selected tree and omits empty directories.

For testing Anneal itself across changes to a real repository, use
[acceptance scenarios](scenarios.md). A scenario owns a private writable Git
checkout and can compare affected, full, warm, and clean runs across edits or
revision swaps. The immutable source used by a language rule stays read-only.
