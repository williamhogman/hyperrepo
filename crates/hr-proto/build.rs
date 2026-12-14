//! Compiles `proto/hyperrepo/v1/hyperrepo.proto` into tonic stubs in
//! `OUT_DIR`. Generated code is never checked in.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    let descriptors = protox::compile(["hyperrepo/v1/hyperrepo.proto"], ["proto"])?;
    // `bytes(".")`: every protobuf `bytes` field is a `bytes::Bytes`, so a
    // server hands out slices of mapped store files and a client keeps
    // received frames without copying them (store-formats spike, wire.rs).
    tonic_prost_build::configure().bytes(".").compile_fds(descriptors)?;
    Ok(())
}
