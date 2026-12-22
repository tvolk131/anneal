"""Protobuf contracts: pinned protoc descriptors and generated messages.

    load("//third_party/anneal_contracts:protobuf.bzl", "protoc")

    protoc(name = "current", src = "orders.proto", protoc = "//tools:protoc", python = True)

`protoc` publishes `<name>.binpb` (a descriptor set without source info, so
comment-only edits cut off downstream) and optionally `py_<name>/`.
"""

load(":core.bzl", "check", "generator", "quote", "shell")

def protoc(name, src, protoc, include = ".", python = False, descriptor = True, extra_srcs = None, deterministic = True):
    """Producer: run a pinned `protoc` archive (an `http_archive` label) on `src`."""
    check(python or descriptor, "{}: enable python or descriptor".format(name))
    if include != ".":
        check(src.startswith(include + "/"), "{}: src {} is not under include {}".format(name, src, include))
    rel = src[len(include) + 1:] if include != "." else src
    py_out = "py_" + name
    flags = ["-I", quote(include)]
    if descriptor:
        flags.append("--descriptor_set_out=" + quote(name + ".binpb"))
    if python:
        flags.append("--python_out=" + py_out)
    generator(
        name = name,
        srcs = [src] + (extra_srcs or []),
        deps = {protoc: "_protoc"},
        outs = [name + ".binpb"] if descriptor else None,
        out_dirs = [py_out] if python else None,
        cmd = shell(
            "bin=",
            "for c in _protoc/bin/protoc _protoc/protoc/bin/protoc _protoc/*/bin/protoc; do",
            '    if [ -f "$c" ]; then bin="$c"; break; fi',
            "done",
            'if [ -z "$bin" ]; then echo "protoc binary not found under _protoc" >&2; exit 1; fi',
            'cp "$bin" ./.protoc && chmod 755 ./.protoc',
            "mkdir -p " + py_out if python else None,
            "./.protoc " + " ".join(flags) + " " + quote(rel),
            "rm -f ./.protoc",
        ),
        deterministic = deterministic,
    )
