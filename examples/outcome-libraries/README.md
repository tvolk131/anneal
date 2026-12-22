# Versioned rule libraries

`workspace/` loads a static-page macro from the external library
`web_rules`. `web_rules` in turn loads shell quoting from `shell_kit`. Both
libraries are published as plain directories in `index/`:

```text
index/
  shell_kit/1.0.0/   quote()
  shell_kit/1.1.0/   quote(), join()
  web_rules/2.0.0/   static_page(name, title, body)        needs shell_kit ^1.0
  web_rules/2.1.0/   static_page(..., lang = DEFAULT_LANG) needs shell_kit ^1.1
workspace/
  anneal.libraries.toml   web = { library = "web_rules", version = "^2.0" }
  anneal.libraries.lock   committed: web_rules 2.0.0, shell_kit 1.1.0
  site/BUILD              load("@web//:defs.bzl", "static_page")
```

Run these commands from `workspace/` inside the Anneal development shell,
which provides the `posix-runtime` toolchain the macro's genrule uses:

```sh
anneal libraries sync --locked      # materialize exactly what the lock pins
anneal libraries list
#   @web -> web_rules 2.0.0 [ok] example:web_rules/2.0.0
#     @shell -> shell_kit 1.1.0 [ok] example:shell_kit/1.1.0
anneal build //site:index
anneal inspect --text //site:index  # <html><head><title>Hello …
```

The manifest allows `^2.0`, but `sync` keeps the locked 2.0.0. Upgrading is
an explicit step that rewrites the lock:

```sh
anneal libraries update web_rules   # web_rules 2.0.0 -> 2.1.0
anneal build //site:index           # reruns: the page now has lang="en"
```

`site/BUILD` cannot load `@shell`. Only `web_rules` declared it. To use it
from the workspace, add it to `anneal.libraries.toml`. `web_rules 2.1.0`
loads `//:lang.bzl`, which resolves inside the library, not the workspace.

Try the failure modes:

- **Loads never fetch.** Delete `.anneal/libraries/`. `anneal describe`
  fails with a hint to run `anneal libraries sync`.
- **Tampering is detected.** Edit a file under `.anneal/libraries/` after
  `chmod u+w`. Loads and `anneal libraries check` refuse the tree, and
  `anneal libraries sync` restores it.
- **Releases are immutable.** Edit `index/web_rules/2.0.0/defs.bzl` and
  delete the store. `sync` refuses the changed release and does not pick
  2.1.0 instead. `anneal libraries update web_rules` would accept it.

`scripts/outcome-libraries/run.py` performs all of these steps against a
scratch copy and records the results in
`docs/benchmarks/outcome-libraries.md`. It also packs the in-repo stdlib
macros (`stdlib/compatibility`, `stdlib/contracts`) as libraries and loads
them. See `docs/libraries.md` for the formats and the security model.
