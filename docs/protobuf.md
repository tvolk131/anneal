# Protobuf and gRPC for Rust

The [Protobuf example](../examples/protobuf) generates Prost messages and Tonic
client and server code with a reusable [Starlark macro](../examples/protobuf/protobuf.bzl).
It uses `cargo_workspace` and `genrule`. The [generator](../examples/protobuf/generator/src/main.rs)
uses Protox to compile descriptors in Rust, so no host `protoc`, plugin installation,
or application `build.rs` is needed.

## Run the example

From the repository root, enter `nix develop` and run the following commands.
The first build needs access to crates.io for checksum-verified dependencies
from the two Cargo lockfiles. Cargo compilation, code generation and the test
run offline.

```sh
RUSTC_WRAPPER='' cargo build -j 2 -p anneal-cli -p anneal-rustc-wrapper
root="$PWD/examples/protobuf"
target/debug/anneal --workspace-root "$root" --jobs 2 build //schema:bindings
target/debug/anneal --workspace-root "$root" --jobs 2 test //app:greetings
```

The [smoke test](../examples/protobuf/app/src/lib.rs) passes an imported
`common.Person` through the generated `GreeterClient` and `GreeterServer` and
checks the reply `Hello, Ada!`. It exercises gRPC routing, framing and Prost
serialization in process. It does not open a socket or test HTTP/2 or TLS.

To inspect the generated modules in the working tree, run the following
commands in the same shell. The last command removes the materialized copies.

```sh
target/debug/anneal --workspace-root "$root" materialize //app:greetings
cat "$root/app/generated/bindings.rs"
target/debug/anneal --workspace-root "$root" materialize --clean //app:greetings
```

## Reuse the macro

Copy `protobuf.bzl` and the `generator/` package into an Anneal workspace.
Declare one entry file per target in the schema package's `BUILD` file.

```python
load("//:protobuf.bzl", "rust_proto")

rust_proto(
    name = "bindings",
    generator = "//generator:generator",
    src = "greeting.proto",
    imports = ["common/person.proto"],
)
```

Import paths are relative to the schema package root. Declare every local
import, including transitive ones. For shared schemas, use `deps` to supply
`filegroup` targets whose file paths match the import strings. An undeclared
project import fails during generation. Protox supplies the standard Google
well-known types internally. Add `prost-types` to the consuming crate if the
generated Rust code references that crate.

The macro selects `//generator:generator[bin:proto-gen]` and runs that
executable with the entry path in `PROTO_ENTRY` and the output directory in
`PROTO_OUT_DIR`. Each target emits its own `generated/<name>/` tree containing
the package modules and a relative include file named `bindings.rs`. Reserve
that filename when naming packages. For schemas without services, the
generator emits only message and enum bindings.

In the consuming Cargo package, the example maps the `generated/bindings/`
tree to `generated/` alongside `Cargo.toml` and includes its module index from
`src/lib.rs`.

```python
cargo_workspace(
    name = "greetings",
    data = {"//schema:bindings": "generated"},
)
```

```rust
include!("../generated/bindings.rs");
```

For multiple targets in the same schema package, a list such as
`data = ["//schema:bindings", "//schema:people"]` preserves their separate
`generated/bindings/` and `generated/people/` directories.

See the [application manifest](../examples/protobuf/app/Cargo.toml) for compatible
runtime dependencies. The example disables Tonic transport helpers and accepts a
Tower service directly. For a networked client, supply a configured channel to
the generated client's `new` method and enable the relevant Tonic transport
features in the consuming crate.

The generation action is deterministic. Its inputs include the built generator,
the entry file and all declared imports. Editing an import reruns generation.
The generated tree's content determines whether downstream Cargo build and test
compilation can reuse cached results. For example, adding a message to
`common/person.proto` changes the generated code and rebuilds the application.
Appending a blank line reruns generation but leaves the Rust code unchanged,
so Anneal can reuse the cached Cargo results.

Run `cargo test -p anneal-analysis --test protobuf` for the
[analysis tests](../crates/anneal-analysis/tests/protobuf.rs). They verify the
input selection and routing, including two targets in one schema package,
without downloading the example's crates.
