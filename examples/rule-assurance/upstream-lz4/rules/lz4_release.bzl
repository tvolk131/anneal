"""Reusable `.bzl` macros for compiling and packaging pinned upstream lz4/lz4."""

LZ4_C_SRCS = [
    "upstream/lib/lz4.c",
    "upstream/lib/lz4hc.c",
    "upstream/lib/lz4frame.c",
    "upstream/lib/lz4file.c",
    "upstream/lib/xxhash.c",
    "upstream/programs/bench.c",
    "upstream/programs/lorem.c",
    "upstream/programs/lz4cli.c",
    "upstream/programs/lz4io.c",
    "upstream/programs/threadpool.c",
    "upstream/programs/timefn.c",
    "upstream/programs/util.c",
]


def _sh_quote(value):
    return "'" + value.replace("'", "'\\''") + "'"


def lz4_cli_binary(name, src_tree, out = "lz4"):
    """Compile the upstream lz4 CLI from a pinned `github_repository` tree."""
    srcs_joined = " ".join(LZ4_C_SRCS)
    cmd = (
        "cc -O2 -Iupstream/lib -Iupstream/programs "
        + "-DLZ4_DISABLE_DEPRECATE_WARNINGS "
        + srcs_joined
        + " -o "
        + _sh_quote(out)
    )
    genrule(
        name = name,
        deps = {src_tree: "upstream"},
        outs = [out],
        toolchains = ["rust", "posix-runtime"],
        cmd = cmd,
        deterministic = True,
    )


def lz4_compressed_asset(name, cli, src_tree, src_rel, out):
    """Compress an upstream source file using the compiled `lz4` CLI."""
    cmd = (
        'cp bin/lz4 "$TMPDIR/lz4" && chmod 755 "$TMPDIR/lz4" '
        + '&& "$TMPDIR/lz4" -q -c '
        + _sh_quote("upstream/" + src_rel)
        + " > "
        + _sh_quote(out)
    )
    genrule(
        name = name,
        deps = {
            cli: "bin/lz4",
            src_tree: "upstream",
        },
        outs = [out],
        toolchains = ["posix-runtime"],
        cmd = cmd,
        deterministic = True,
    )


def lz4_release_manifest(
        name,
        cli,
        compressed,
        src_tree,
        release_name,
        upstream_repo,
        upstream_rev,
        out,
        flawed = False):
    """Generate a release manifest over upstream artifacts (clean or flawed)."""
    flawed_flag = " --flawed" if flawed else ""
    cmd = (
        "python3 -I tools/gen_upstream_manifest.py"
        + flawed_flag
        + " --release-name "
        + _sh_quote(release_name)
        + " --upstream-repo "
        + _sh_quote(upstream_repo)
        + " --upstream-rev "
        + _sh_quote(upstream_rev)
        + " --out "
        + _sh_quote(out)
        + " bin/lz4 README.md.lz4 upstream/LICENSE"
    )
    genrule(
        name = name,
        srcs = ["tools/gen_upstream_manifest.py"],
        deps = {
            cli: "bin/lz4",
            compressed: "README.md.lz4",
            src_tree: "upstream",
        },
        outs = [out],
        toolchains = ["python"],
        cmd = cmd,
        deterministic = True,
    )
