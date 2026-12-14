use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=revision.txt");
    let revision: u32 = fs::read_to_string("revision.txt")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("revision.rs"), format!("{revision}u32")).unwrap();
}
