# Prost and Tonic with Anneal

[Run the example or reuse the macro](../../docs/protobuf.md).

The [schema](schema/greeting.proto) imports a [message](schema/common/person.proto).
The [generator](generator/src/main.rs) produces Rust bindings for both packages.
The [application test](app/src/lib.rs) makes an in-process gRPC call with those bindings.
