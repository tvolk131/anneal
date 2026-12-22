"""GraphQL contracts: a normalized schema and per-consumer operation checks.

    load("//third_party/anneal_contracts:graphql.bzl", "graphql_schema", "graphql_operations_test")

    graphql_schema(name = "contract", srcs = ["schema.graphql"], node_modules = "//tools:npm[env]")

    # In each client package (the consumer owns which schema it checks against):
    graphql_operations_test(name = "ops", schema = "//schema:contract",
                            documents = ["operations/orders.graphql"], node_modules = "//tools:npm[env]")

The schema is built and printed with graphql-js `lexicographicSortSchema`,
so reordering types or fields, comments and formatting cut off downstream.
"""

load(":core.bzl", "check", "contract_test", "generator", "quote", "shell", "tool_path")

def graphql_schema(name, srcs, node_modules, out = None, deterministic = True):
    """Producer: one canonical SDL file from one or more `.graphql` sources."""
    check(srcs, "{}: srcs must not be empty".format(name))
    out = out or name + ".graphql"
    generator(
        name = name,
        srcs = srcs,
        deps = {node_modules: "node_modules"},
        tools = ["graphql_contract"],
        toolchains = ["node"],
        outs = [out],
        cmd = shell(" ".join(["node", tool_path("graphql_contract"), "schema", quote(out)] + [quote(s) for s in srcs])),
        deterministic = deterministic,
    )

def graphql_operations_test(name, schema, documents, node_modules):
    """Consumer check: every operation in `documents` validates against `schema`."""
    check(documents, "{}: documents must not be empty".format(name))
    contract_test(
        name = name,
        srcs = documents,
        inputs = {schema: "_schema.graphql", node_modules: "node_modules"},
        tools = ["graphql_contract"],
        toolchains = ["node"],
        cmd = shell(" ".join(["node", tool_path("graphql_contract"), "validate", "_schema.graphql"] + [quote(d) for d in documents])),
    )
