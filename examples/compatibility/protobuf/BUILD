load("//compat:compat.bzl", "protobuf_compat_test", "protobuf_descriptor_set")

# Current contract, compiled by the pinned upstream protoc.
protobuf_descriptor_set(
    name = "current",
    srcs = ["orders.proto"],
    protoc = "//tools:protoc",
)

# Released v1 contract that deployed consumers were generated from.
protobuf_descriptor_set(
    name = "released_v1",
    srcs = ["released/v1/orders.proto"],
    include = "released/v1",
    protoc = "//tools:protoc",
)

# Static descriptor rules plus cross-version wire round trips through the
# pinned upstream Python runtime: v1 writer -> current reader and back.
protobuf_compat_test(
    name = "compat",
    previous = "//protobuf:released_v1",
    current = "//protobuf:current",
    runtime = "//tools:pyprotobuf",
)
