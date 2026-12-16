//! Volumes for Kubernetes on a Nook host: datasets over NFS, and block devices
//! over NVMe/TCP. It speaks the Container Storage Interface to Kubernetes and
//! the API to the host, with a certificate that can do nothing but this.

#[cfg(target_os = "linux")]
pub mod controller;
#[cfg(target_os = "linux")]
pub mod identity;
#[cfg(target_os = "linux")]
pub mod node;
#[cfg(target_os = "linux")]
pub mod nvme;

#[allow(clippy::all, deprecated, rustdoc::all)]
pub mod csi {
    tonic::include_proto!("csi.v1");
}

/// The driver's name in Kubernetes, which every volume made with it keeps.
pub const DRIVER: &str = "csi.nook.kashalls.github.io";
/// Where a dataset is mounted on the host.
pub const PATH: &str = "path";
/// What to connect to for a block device.
pub const NQN: &str = "nqn";

/// The name that the Kubernetes node `node` connects with.
pub fn host_nqn(node: &str) -> String {
    format!("nqn.2026-12.io.github.kashalls:nook-csi:{node}")
}
