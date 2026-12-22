# FIXTURE SIMULATION: a billing SDK generated with the pinned protoc for this
# example, not a published package. It is the subject of the break / repair
# loop in scripts/outcome-compatibility/run.py (renumbered fields, removed
# enum values, renamed messages).
load("//compat:compat.bzl", "protobuf_python_sdk", "sdk_compat_test")

protobuf_python_sdk(
    name = "sdk_v1",
    protoc = "//tools:protoc",
    include = "released/v1",
    srcs = ["billing/v1/billing.proto"],
)

protobuf_python_sdk(
    name = "sdk",
    protoc = "//tools:protoc",
    include = "proto",
    srcs = ["billing/v1/billing.proto"],
)

sdk_compat_test(
    name = "compat",
    previous = ["//sdk/billing:sdk_v1", "//tools:protobuf_7_34_1"],
    current = ["//sdk/billing:sdk", "//tools:protobuf_7_34_1"],
    modules = ["billing.v1.billing_pb2"],
    client = "//sdk/billing:client",
    cases = "//sdk/billing:cases",
)

filegroup(name = "client", srcs = ["client/client.py"])
filegroup(name = "cases", srcs = ["cases.json"])
