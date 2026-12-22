# FIXTURE SIMULATION: "relay" is a TOML-configured service written for this
# example, not a published release. Its config format evolves additively here;
# scripts/outcome-compatibility/run.py breaks and repairs it (renamed keys,
# narrowed enums, tighter bounds, a stricter validator).
load("//compat:compat.bzl", "config_compat_test")

filegroup(name = "schema_v1", srcs = ["released/v1/relay.schema.json"])
filegroup(name = "schema", srcs = ["relay.schema.json"])
filegroup(name = "deployed", srcs = ["deployed/edge.toml", "deployed/internal.toml"])
filegroup(name = "relay", srcs = ["relay.py"])

config_compat_test(
    name = "compat",
    previous = "//config/relay:schema_v1",
    current = "//config/relay:schema",
    format = "toml",
    configs = "//config/relay:deployed",
    tools = {"//config/relay:relay": "relay.py"},
    check_cmd = "python3 -I {tools}/relay.py --check {config}",
)
