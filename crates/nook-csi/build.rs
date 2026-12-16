fn main() -> Result<(), Box<dyn std::error::Error>> {
    // csi.proto of https://github.com/container-storage-interface/spec at
    // v1.14.0, under the Apache License 2.0.
    let proto = "proto/csi.proto";
    println!("cargo:rerun-if-changed={proto}");
    let fds = protox::compile([proto], ["proto"])?;
    tonic_prost_build::configure()
        .generate_default_stubs(true)
        .compile_fds(fds)?;
    Ok(())
}
