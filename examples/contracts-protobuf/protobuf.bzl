"""Protoc-based Protobuf macros over Anneal's generic `genrule`."""

def protoc_python(name, src, include):
    """Run pinned protoc on src, emitting `<name>.binpb` and `py_<name>/orders_pb2.py`.

    The descriptor set omits source info, so comment-only edits produce
    byte-identical outputs and downstream actions cut off.
    """
    py_out = "py_" + name
    genrule(
        name = name,
        srcs = [src],
        deps = {"//tools:protoc": "protoc"},
        outs = [name + ".binpb"],
        out_dirs = [py_out],
        cmd = """set -eu
bin=protoc/bin/protoc
[ -f "$bin" ] || bin=protoc/protoc/bin/protoc
cp "$bin" ./.protoc && chmod 755 ./.protoc
mkdir -p {py}
./.protoc -I {inc} --descriptor_set_out={name}.binpb --python_out={py} {rel}
rm -f ./.protoc
""".format(py = py_out, inc = include, name = name, rel = src[len(include) + 1:] if include != "." else src),
        deterministic = True,
    )
