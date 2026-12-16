//! Names of container images.

mod digest;
mod key;
mod reference;
mod signer;

pub use digest::Digest;
pub use key::PublicKey;
pub use reference::Reference;
pub use signer::{GithubWorkflow, SignedBy};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("{0:?} is not an image reference: {1}")]
    Reference(String, &'static str),
    #[error("{0:?} is not a sha256 digest")]
    Digest(String),
    #[error(
        "not the public key that `cosign generate-key-pair` writes to cosign.pub (P-256, in PEM)"
    )]
    Key,
}
