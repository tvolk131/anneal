use std::{env, error::Error, fs};

fn main() -> Result<(), Box<dyn Error>> {
    let entry = env::var("PROTO_ENTRY")?;
    let out_dir = env::var("PROTO_OUT_DIR")?;
    let descriptors = protox::compile([entry], ["."])?;

    fs::create_dir_all(&out_dir)?;
    tonic_prost_build::configure()
        .out_dir(out_dir)
        .include_file("bindings.rs")
        .build_transport(false)
        .compile_fds(descriptors)?;
    Ok(())
}
