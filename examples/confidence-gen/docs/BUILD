# Reviewers read the committed OpenAPI document. The consumer routes the
# exported document to that exact path, so `anneal gen` refreshes the clean
# committed copy and verification reports any drift.
command_test(
    name = "openapi",
    deps = {"//api:openapi": "openapi.json"},
    cmd = "grep -q '\"openapi\": \"3.1.0\"' openapi.json",
    deterministic = True,
)
