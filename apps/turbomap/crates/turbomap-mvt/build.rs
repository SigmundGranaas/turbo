//! The tile schema's Rust types. `protox` reads the schema in Rust, so a build needs no `protoc` on the machine.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/vector_tile.proto");
    let schema = protox::compile(["proto/vector_tile.proto"], ["proto/"])?;
    prost_build::compile_fds(schema)?;
    Ok(())
}
