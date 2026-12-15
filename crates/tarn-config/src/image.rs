//! Names of container images.

mod digest;
mod reference;

pub use digest::Digest;
pub use reference::Reference;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("{0:?} is not an image reference: {1}")]
    Reference(String, &'static str),
    #[error("{0:?} is not a sha256 digest")]
    Digest(String),
}
