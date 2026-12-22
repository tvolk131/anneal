# FIXTURE SIMULATION: libmeter is a small C library written for this example,
# not a published release. It exercises ABI causes that real zlib releases
# never break (struct layout, constants, removed symbols) and is the subject
# of the break / repair loop in scripts/outcome-compatibility/run.py.
load("//compat:compat.bzl", "abi_compat_test", "c_shared_library")

c_shared_library(
    name = "libmeter_v1",
    srcs = ["released/v1/meter.c"],
    hdrs = ["released/v1/include/meter.h"],
    include = "released/v1/include",
    soname = "libmeter.so.1",
)

c_shared_library(
    name = "libmeter",
    srcs = ["meter.c"],
    hdrs = ["include/meter.h"],
    include = "include",
    soname = "libmeter.so.1",
)

filegroup(name = "headers_v1", srcs = ["released/v1/include/meter.h"])
filegroup(name = "headers", srcs = ["include/meter.h"])
filegroup(name = "client", srcs = ["client/main.c"])
filegroup(name = "spec", srcs = ["spec.json"])

abi_compat_test(
    name = "compat",
    previous = "//native/meter:libmeter_v1",
    current = "//native/meter:libmeter",
    previous_headers = "//native/meter:headers_v1",
    current_headers = "//native/meter:headers",
    client = "//native/meter:client",
    spec = "//native/meter:spec",
)
