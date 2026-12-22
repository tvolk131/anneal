# Pinned repository sources (`github_repository` and `git_repository`)

Use `github_repository` and `git_repository` to import an external Git
repository at an immutable commit as a content-addressed directory tree
(`ArtifactKind::Tree`). Both rules require two explicit pins: a full
40-character hexadecimal Git commit SHA (`rev`) and the archive checksum
(`sha256` or `sha512`).

Anneal lowers both rules through the same native fixed-output download and
offline extraction pipeline as `http_archive`. It never runs host `git`,
never reads `~/.gitconfig` or SSH credentials, and never executes hooks,
filters, or scripts from the fetched repository.

## `github_repository`

```python
github_repository(
    name = "widget",
    repo = "acme/widget",
    rev = "0123456789abcdef0123456789abcdef01234567",
    sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
)
```

By default, `github_repository`:

- fetches `https://github.com/<owner>/<repo>/archive/<rev>.tar.gz`
  (or `.zip` when `archive_type = "zip"`),
- verifies the compressed archive bytes against `sha256` (or `sha512`)
  before writing them to the CAS or running extraction,
- strips GitHub's `<repo>-<rev>` top-level directory unless `strip_prefix`
  overrides it, and
- exports the extracted directory as an immutable `Tree` at `out_dir`
  (defaulting to the target name).

To extract a subdirectory or point at an internal/air-gapped mirror, set
`strip_prefix`, `out_dir`, or `archive_url`:

```python
github_repository(
    name = "widget_core",
    repo = "acme/widget",
    rev = "0123456789abcdef0123456789abcdef01234567",
    archive_url = "https://mirror.example/github/acme/widget/0123456789abcdef0123456789abcdef01234567.tar.gz",
    sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    strip_prefix = "widget-0123456789abcdef0123456789abcdef01234567/crates/core",
    out_dir = "vendor/widget-core",
)
```

## `git_repository`

For canonical GitHub HTTPS remotes (`https://github.com/<owner>/<repo>` or
`https://github.com/<owner>/<repo>.git`), `git_repository` derives the
commit archive URL and `<repo>-<rev>` prefix automatically when `archive_url`
is omitted:

```python
git_repository(
    name = "widget",
    remote = "https://github.com/acme/widget.git",
    rev = "0123456789abcdef0123456789abcdef01234567",
    sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
)
```

For non-GitHub remotes (such as GitLab, Codeberg, Forgejo, or an internal
archive mirror), supply an explicit HTTP(S) `archive_url` whose path contains
the full pinned 40-hex commit `rev`, plus `strip_prefix` if the archive wraps
files in a top-level directory:

```python
git_repository(
    name = "helper",
    remote = "https://gitlab.example/team/helper.git",
    rev = "0123456789abcdef0123456789abcdef01234567",
    archive_url = "https://gitlab.example/team/helper/-/archive/0123456789abcdef0123456789abcdef01234567/helper-0123456789abcdef0123456789abcdef01234567.tar.gz",
    sha256 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
    strip_prefix = "helper-0123456789abcdef0123456789abcdef01234567",
    out_dir = "third_party/helper",
)
```

When `archive_url` is explicitly provided on `git_repository` and
`strip_prefix` is omitted, Anneal extracts the archive without implicit prefix
stripping (matching `http_archive`).

## Computing pins

1. Resolve the exact 40-character commit SHA you intend to consume (for
   example via `git ls-remote` or your forge's commit page). Branches, tags,
   refs, and abbreviated SHAs are rejected at analysis time.
2. Download the commit archive, inspect its contents, and compute the
   checksum of the **compressed archive file**:
   - SHA-256: `shasum -a 256 archive.tar.gz` or `sha256sum archive.tar.gz`
   - SHA-512 SRI: `printf 'sha512-%s\n' "$(openssl dgst -sha512 -binary archive.tar.gz | openssl base64 -A)"`
3. Record both `rev` and `sha256` (or `sha512`) in the `BUILD` target. When
   updating to a new revision, update `rev`, `archive_url` (if set),
   `strip_prefix` (if it embeds the commit), and the checksum together.

## Attributes

| Attribute | Rule(s) | Required | Description |
|---|---|---|---|
| `repo` | `github_repository` | Yes | GitHub `owner/repo` slug (no URL, no `.git` suffix). |
| `remote` | `git_repository` | Yes | HTTP(S) repository URL without credentials, query, or `#` fragment. |
| `rev` | Both | Yes | Full 40-character hexadecimal Git commit SHA. |
| `sha256` | Both | One of `sha256`/`sha512` | 64-character hex SHA-256 digest of the compressed archive. |
| `sha512` | Both | One of `sha256`/`sha512` | `sha512-<base64>` SRI digest of the compressed archive. |
| `archive_url` | Both | Non-GitHub `git_repository`; optional otherwise | Explicit HTTP(S) commit archive URL (no credentials or `#` fragment). Its path must contain the full 40-hex `rev`. |
| `out_dir` | Both | No | Clean relative output directory path for the exported `Tree`. Defaults to the target name. |
| `strip_prefix` | Both | No | Clean relative directory prefix stripped from the archive. Defaults to `<repo>-<rev>` for `github_repository` and GitHub-inferred `git_repository`, and unset for explicit `archive_url` on `git_repository`. |
| `archive_type` | Both | No | Explicit `"tar"` or `"zip"`. Defaults to `"zip"` when the archive URL path ends with `.zip`, otherwise `"tar"`. |

## Execution, verification, and caching

Each target lowers to two actions and reads zero workspace files during
analysis:

1. **Fixed-output fetch (`CachePolicy::FixedOutput`, platform-independent):**
   Anneal downloads the archive in-process over its pure-Rust `rustls` stack
   with compiled-in Mozilla roots (`webpki-roots`). Before admitting any bytes
   to the CAS or launching extraction, the executor verifies the archive
   against `sha256` or `sha512`. A mismatch fails closed with
   `FixedOutputMismatch`, leaves the bad bytes out of the CAS, and never runs
   extraction.
2. **Offline deterministic extraction (`CachePolicy::Deterministic`, `local_extraction`):**
   - `.zip` archives extract in-process via Anneal's pure-Rust zip extractor
     with no external toolchain dependency.
   - Tarballs extract inside a sealed, network-denied sandbox using
     `posix-runtime` `tar` and `cp -R -P`, rejecting missing or symlinked
     `strip_prefix` roots.
   - The resulting directory is captured into the CAS as a canonical immutable
     `ArtifactKind::Tree` (mtimes omitted, permissions normalized to the
     executable bit).

Once fetched, SHA-256 pinned archives are cached by content digest in the
local CAS (and remote cache when configured) and shared across targets,
mirrors, and rules (`github_repository`, `git_repository`, and
`http_archive`). Extracted trees are cached locally via `local_extraction`, so
subsequent builds run completely offline.

## Scope and isolation model

`github_repository` and `git_repository` are intentionally **commit-archive
rules**, not live `git clone`/`git checkout` wrappers:

- **Why archive-only:** Anneal keeps build sandboxes free of host DNS/TLS CA
  trust stores, host Git configuration, SSH agents, and credential helpers.
  Running arbitrary `git` transport/checkout inside a build action would
  require weakening sandbox isolation, exposing host CA/network configuration
  or external `git` binaries, and defending against Git hooks, smudge/clean
  filters, and non-deterministic pack/checkout behavior across Git versions.
  Pure-Rust fixed-output HTTP(S) downloads verified by checksum preserve
  Anneal's sandbox contract identically on macOS and Linux, including
  zero-Nix environments.
- **No repository scripts run:** Extracting an archive treats every file
  (including `configure`, `Makefile`, or `.git/hooks/*`) strictly as inert
  read-only data.
- **Limits:**
  - Private repositories requiring SSH keys or interactive Git credentials are
    not supported directly; mirror a pinned commit archive over an accessible
    internal HTTP(S) endpoint or vendor the source.
  - Git submodules and Git LFS pointers are not fetched automatically; pin
    each sub-repository as its own target or publish a self-contained mirror
    archive.
  - Because the checksum authenticates the compressed archive bytes rather
    than reconstructing Git commit history, inspect the archive before pinning
    (or before updating a hash if an upstream forge ever repacks an archive),
    or host immutable archives on your own mirror.
