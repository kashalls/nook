//! Fetches container images and packs each into one read-only file that the
//! kernel verifies as it reads.
//!
//! Everything here reads untrusted input: registry answers, manifests and
//! layers. Nothing is written but the downloaded blobs, under names this crate
//! chooses, and the packed image; layers are never unpacked.

#![cfg(unix)]

mod digest;
mod flatten;
mod http;
mod pack;
mod registry;
mod signature;
mod spec;
mod tree;
mod user;
mod verity;

pub use flatten::{GATEWAY, Layer, Limits, flatten};
pub use http::{Http, Https, Response};
pub use nook_config::{Digest, ImageError, PublicKey, Reference, SignedBy};
pub use pack::{Packed, pack};
pub use registry::{Client, Config, Descriptor, Image, stored};
pub use signature::{Signature, check_signed};
pub use spec::{Capability, Container, Mount};
pub use user::{Accounts, User};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Image(#[from] ImageError),
    #[error("{what} is {got}, not {want}")]
    Mismatch {
        what: String,
        want: String,
        got: String,
    },
    #[error("{digest} has no signature by {signer}; the registry has {found} for it")]
    Unsigned {
        digest: Digest,
        signer: String,
        found: usize,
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
