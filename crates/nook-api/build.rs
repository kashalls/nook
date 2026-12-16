fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto = "proto/nook/v1alpha1/nook.proto";
    println!("cargo:rerun-if-changed={proto}");
    let fds = protox::compile([proto], ["proto"])?;
    tonic_prost_build::configure().compile_fds(fds)?;
    Ok(())
}
