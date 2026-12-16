use std::io::{self, Read};

use nook_config::Digest;
use sha2::{Digest as _, Sha256};

/// Hashes and counts what is read through it, and fails past `limit` bytes.
pub(crate) struct Hashing<R> {
    inner: R,
    hash: Sha256,
    read: u64,
    limit: u64,
}

impl<R: Read> Hashing<R> {
    pub fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            hash: Sha256::new(),
            read: 0,
            limit,
        }
    }

    pub fn finish(self) -> (Digest, u64) {
        (
            Digest::from(<[u8; 32]>::from(self.hash.finalize())),
            self.read,
        )
    }
}

impl<R: Read> Read for Hashing<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        if self.read > self.limit {
            return Err(io::Error::other(format!("more than {} bytes", self.limit)));
        }
        self.hash.update(&buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_past_the_limit_fails() {
        let mut out = Vec::new();
        let mut r = Hashing::new(&b"abcd"[..], 4);
        r.read_to_end(&mut out).unwrap();
        assert_eq!(r.finish(), (Digest::of(b"abcd"), 4));
        assert!(
            Hashing::new(&b"abcde"[..], 4)
                .read_to_end(&mut out)
                .is_err()
        );
    }
}
