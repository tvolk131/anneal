load("//compat:compat.bzl", "openapi_compat_test")

# The current OpenAPI document is generated from the service code, never committed.
genrule(
    name = "spec",
    srcs = ["service.py"],
    outs = ["openapi.json"],
    toolchains = ["python"],
    cmd = "python3 -I service.py > openapi.json",
    deterministic = True,
)

filegroup(name = "app", srcs = ["service.py"])

# Released 1.0.0 snapshot: the contract and the implementation clients were built against.
filegroup(name = "released_v1_spec", srcs = ["released/v1/openapi.json"])

filegroup(name = "released_v1_app", srcs = ["released/v1/service.py"])

# Old-client requests with the status each received from 1.0.0.
filegroup(name = "recorded", srcs = ["probes/exchanges.json"])

# Clients built from 1.0.0 must keep working: spec rules plus a live replay of
# recorded requests against the 1.0.0 and the current implementation.
openapi_compat_test(
    name = "compat",
    previous = "//openapi:released_v1_spec",
    current = "//openapi:spec",
    probes = "//openapi:recorded",
    previous_app = "//openapi:released_v1_app",
    current_app = "//openapi:app",
)

# 0.9 clients are deliberately unsupported: the history endpoint was retired.
# This passes only while that removal is the one and only break.
filegroup(name = "released_v0_spec", srcs = ["released/v0/openapi.json"])

openapi_compat_test(
    name = "v0_retired",
    previous = "//openapi:released_v0_spec",
    current = "//openapi:spec",
    expect_break = ["openapi.operation_removed@GET /items/{item_id}/history"],
)
