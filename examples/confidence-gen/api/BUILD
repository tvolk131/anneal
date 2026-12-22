cargo_workspace(name = "api")

# Run the compiled exporter. The action is deterministic, so a Rust edit
# that leaves the document byte-identical stops here: the client generator
# and the frontend hit the cache.
genrule(
    name = "openapi",
    deps = ["//api:api[bin:openapi]"],
    outs = ["openapi.json"],
    cmd = "./openapi > $(OUTS)",
    deterministic = True,
)
