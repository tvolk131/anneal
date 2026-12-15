# Pinned Git dependencies in `cargo_workspace`

Use `git_sources` when the workspace commits `Cargo.lock` and has no committed
`vendor/` directory. Each Git dependency needs two pins. Cargo records the
resolved Git commit in the lockfile. Anneal verifies the SHA-256 of a
gzip-compressed tar archive before extracting it.

## Add a pin

1. Resolve the dependency with Cargo and commit the updated lockfile. Copy the
   complete `source` string from its `[[package]]` entry, including any query
   and the full 40-digit hexadecimal commit after `#`.
2. Obtain a trusted source archive for that commit. The HTTP(S) URL path must
   contain the full commit. For example, GitHub supports
   `https://github.com/OWNER/REPO/archive/COMMIT.tar.gz`. Check the contents
   against the intended revision and hash the **compressed file** with
   `shasum -a 256 archive.tar.gz` or `sha256sum archive.tar.gz`.
3. Add one entry per locked Git source to the rule. Replace the illustrative
   repository, commit and hash below with the values from your project.

```python
cargo_workspace(
    name = "app",
    git_sources = {
        "git+https://github.com/example/helper?tag=v1.0.0#0123456789abcdef0123456789abcdef01234567": {
            "url": "https://github.com/example/helper/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
            "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        },
    },
)
```

The original dependency may use the default branch, `branch`, `tag`, or
`rev`. Keep the lockfile's exact encoding in the key, including sequences
such as `%2F`. When Cargo resolves a different commit, update the key, URL
and hash together. Missing, unused and mismatched pins fail analysis.

## What runs

The executor uses its fixed-output cache or downloads the archive and checks
its hash. A mismatch stops the build before extraction. The hash authenticates
the bytes you selected. Anneal does not reconstruct Git history to prove the
archive came from a particular commit. If a forge repacks an archive, inspect
the replacement before changing its hash or use an immutable mirror.

Anneal unpacks each Git archive into a separate directory source under
`vendor/` and merges source replacement into the staged Cargo configuration.
Registry packages still use their lockfile checksums. Cargo can resolve the
same package name and version from both sources. Builds and tests run with
`--offline --locked` and need no Git checkout, credentials or host Cargo cache.
Changing either pin selects fresh Cargo target state.

## Archive layout and limits

The tarball must contain one top-level directory with a buildable package
manifest directly inside it, for example `helper-COMMIT/Cargo.toml` and
`helper-COMMIT/src/lib.rs`. Anneal strips the outer directory and generates
`.cargo-checksum.json`. Include all required files in the archive. Anneal
does not initialize submodules or download Git LFS objects.

Use `cargo vendor` and commit its directory and Cargo configuration for
repositories that need nested workspace packages, multiple packages from one
Git source, or manifest rewriting. Omit `git_sources` in that mode.
