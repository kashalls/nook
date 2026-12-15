//! Fetches container images and merges their layers into one tar archive.
//!
//! Everything here reads untrusted input: registry answers, manifests and
//! layers. Nothing is written but the downloaded blobs and the merged archive,
//! both under names this crate chooses; layers are never unpacked.

#![cfg(unix)]

mod digest;
mod flatten;
mod http;
mod reference;
mod registry;
mod tree;

pub use digest::Digest;
pub use flatten::{Layer, Limits, flatten};
pub use http::{Http, Https, Response};
pub use reference::Reference;
pub use registry::{Client, Config, Descriptor, Image};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0:?} is not an image reference: {1}")]
    Reference(String, &'static str),
    #[error("{0:?} is not a sha256 digest")]
    Digest(String),
    #[error("{what} is {got}, not {want}")]
    Mismatch {
        what: String,
        want: String,
        got: String,
    },
    #[error("{0}: {1}")]
    Http(String, String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0} is over the limit of {1}")]
    TooBig(String, u64),
    #[error("{0}: {1}")]
    Io(String, std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
