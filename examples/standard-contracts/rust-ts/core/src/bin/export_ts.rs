//! Prints the TypeScript contract. Run by `//core:ts` (`rust_ts_bindings`).

fn main() {
    print!("{}", tasks_core::typescript_contract());
}
