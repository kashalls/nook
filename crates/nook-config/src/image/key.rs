use std::fmt;
use std::str::FromStr;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use super::{Digest, ImageError as Error};

/// What a P-256 key's DER starts with, up to the point itself.
const P256: [u8; 27] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
    0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04,
];
const BEGIN: &str = "-----BEGIN PUBLIC KEY-----";
const END: &str = "-----END PUBLIC KEY-----";

/// The public half of a key that signs images, as `cosign generate-key-pair`
/// writes it to `cosign.pub`: ECDSA on P-256.
#[derive(Clone, PartialEq, Eq)]
pub struct PublicKey([u8; 64]);

impl PublicKey {
    /// The uncompressed point.
    pub fn point(&self) -> [u8; 65] {
        let mut out = [4; 65];
        out[1..].copy_from_slice(&self.0);
        out
    }

    fn der(&self) -> Vec<u8> {
        [&P256[..], &self.0].concat()
    }

    /// The digest of its DER, as `openssl pkey -pubin -outform DER | sha256sum`
    /// shows it.
    pub fn fingerprint(&self) -> Digest {
        Digest::of(&self.der())
    }
}

impl FromStr for PublicKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let body: String = s
            .trim()
            .strip_prefix(BEGIN)
            .and_then(|s| s.strip_suffix(END))
            .ok_or(Error::Key)?
            .split_ascii_whitespace()
            .collect();
        let der = BASE64_STANDARD.decode(body).map_err(|_| Error::Key)?;
        let point = der.strip_prefix(&P256).ok_or(Error::Key)?;
        Ok(Self(point.try_into().map_err(|_| Error::Key)?))
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{BEGIN}")?;
        let body = BASE64_STANDARD.encode(self.der());
        for line in body.as_bytes().chunks(64) {
            writeln!(f, "{}", String::from_utf8_lossy(line))?;
        }
        writeln!(f, "{END}")
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", self.fingerprint())
    }
}

impl serde::Serialize for PublicKey {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for PublicKey {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_p256_public_keys() {
        let key = PublicKey([7; 64]);
        let pem = key.to_string();
        assert_eq!(pem.parse::<PublicKey>().unwrap(), key);
        assert_eq!(key.point()[0], 4);

        let mut p384 = key.der();
        p384[22] = 0x22;
        let short = &key.der()[..90];
        for der in [&p384[..], short, &[]] {
            let pem = format!("{BEGIN}\n{}\n{END}\n", BASE64_STANDARD.encode(der));
            assert!(pem.parse::<PublicKey>().is_err(), "{pem}");
        }
        let private = pem.replace("PUBLIC", "PRIVATE");
        for bad in ["", "cosign.pub", BEGIN, &private] {
            assert!(bad.parse::<PublicKey>().is_err(), "{bad}");
        }
    }
}
