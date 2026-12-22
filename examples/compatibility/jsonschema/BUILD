load("//compat:compat.bzl", "json_schema_compat_test")

filegroup(name = "schema", srcs = ["order_created.schema.json"])

filegroup(name = "released_v1", srcs = ["released/v1.schema.json"])

# order.created events that 1.0 producers actually emitted.
filegroup(
    name = "v1_samples",
    srcs = [
        "samples/v1/event-1.json",
        "samples/v1/event-2.json",
    ],
)

# Events are stored and replayed: current consumers must read 1.0 events
# (backward), and 1.0 consumers still in the fleet must read new events (forward).
json_schema_compat_test(
    name = "compat",
    previous = "//jsonschema:released_v1",
    current = "//jsonschema:schema",
    direction = "full",
    previous_samples = "//jsonschema:v1_samples",
)
