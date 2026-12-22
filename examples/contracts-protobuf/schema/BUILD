load("//:protobuf.bzl", "protoc_python")

# Current schema: descriptor set plus protoc-generated Python messages.
protoc_python(
    name = "current",
    src = "orders.proto",
    include = ".",
)

# Released v1 schema: the contract that deployed consumers were built from.
protoc_python(
    name = "released",
    src = "released/v1/orders.proto",
    include = "released/v1",
)

# Rust v1 consumer bindings (Prost messages, Tonic client and server). Protox
# compiles the descriptors, so this path shares no code with protoc.
genrule(
    name = "released_rust",
    srcs = ["released/v1/orders.proto"],
    deps = ["//rust/generator:generator[bin:proto-gen]"],
    env = {"PROTO_ENTRY": "released/v1/orders.proto", "PROTO_OUT_DIR": "generated/released_rust"},
    cmd = "./proto-gen",
    out_dirs = ["generated/released_rust"],
    deterministic = True,
)
