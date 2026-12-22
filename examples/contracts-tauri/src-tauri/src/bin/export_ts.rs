//! Emits TypeScript bindings for `//src-tauri:ts_bindings` using `ts-rs`.

fn main() {
    print!("{}", contracts_tauri_backend::export_typescript_bindings());
}
