# Bytes from the current protoc-generated Python producer, for other consumers.
genrule(
    name = "sample",
    srcs = ["wire.py"],
    deps = {"//schema:current": "schema", "//tools:pyprotobuf": "pylib"},
    toolchains = ["python"],
    outs = ["current.bin"],
    cmd = "python3 -I wire.py produce --pylib pylib --root schema --out current.bin",
    deterministic = True,
)

# Independent wire check: descriptor diff against released v1 plus a
# cross-version runtime matrix (old consumer <-> new producer, and new <-> new).
command_test(
    name = "wire_compat",
    srcs = ["wire.py"],
    deps = {
        "//schema:current": "schema/current",
        "//schema:released": "schema/released",
        "//tools:pyprotobuf": "pylib",
    },
    toolchains = ["python"],
    cmd = "python3 -I wire.py check --pylib pylib --root schema",
    deterministic = True,
)
