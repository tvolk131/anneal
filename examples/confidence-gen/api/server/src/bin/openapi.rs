//! Exports the OpenAPI document for `//api:openapi`.

fn main() {
    print!("{}", orders_server::openapi_json());
}
