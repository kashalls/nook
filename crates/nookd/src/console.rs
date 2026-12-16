//! What the console shows to identify a host: the addresses someone could
//! reach it on and its server certificate's fingerprint.

use std::net::IpAddr;

use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;
use sha2::{Digest, Sha256};

/// Addresses someone on the network could use: no loopback or link-local ones.
pub fn reachable(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local(),
        IpAddr::V6(v6) => !v6.is_loopback() && (v6.segments()[0] & 0xffc0) != 0xfe80,
    }
}

/// The SHA-256 fingerprint of the first certificate in `pem`, as
/// `openssl x509 -noout -fingerprint -sha256` prints it.
pub fn fingerprint(pem: &[u8]) -> Result<String, String> {
    let cert = CertificateDer::pem_slice_iter(pem)
        .next()
        .ok_or("no certificate")?
        .map_err(|e| e.to_string())?;
    let digest = Sha256::digest(cert.as_ref());
    Ok(digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reachable_addresses_count() {
        for ip in ["127.0.0.1", "::1", "169.254.1.1", "fe80::1"] {
            assert!(!reachable(&ip.parse().unwrap()), "{ip}");
        }
        for ip in ["10.0.0.5", "fd00::5", "2001:db8::1"] {
            assert!(reachable(&ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn fingerprints_match_openssl() {
        let pem = "-----BEGIN CERTIFICATE-----\nAAEC\n-----END CERTIFICATE-----\n";
        // sha256 of the bytes 00 01 02
        assert_eq!(
            fingerprint(pem.as_bytes()).unwrap(),
            "AE:4B:32:80:E5:6E:2F:AF:83:F4:14:A6:E3:DA:BE:9D:5F:BE:18:97:65:44:C0:5F:ED:12:1A:CC:B8:5B:53:FC"
        );
        assert!(fingerprint(b"").is_err());
    }
}
