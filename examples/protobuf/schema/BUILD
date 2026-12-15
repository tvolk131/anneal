load("//:protobuf.bzl", "rust_proto")

rust_proto(
    name = "bindings",
    generator = "//generator:generator",
    src = "greeting.proto",
    imports = ["common/person.proto"],
)
