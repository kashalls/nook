//! A minimal PKI for the host API: one CA that signs the host's server
//! certificate and client certificates. A client certificate's role is its
//! subject organization.

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use time::{Duration, OffsetDateTime};

pub const CA_COMMON_NAME: &str = "tarn ca";
pub const ADMIN_ORG: &str = "tarn:admin";
pub const METRICS_ORG: &str = "tarn:metrics";

/// What a client certificate may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The full API, including changes to disks and pools.
    Admin,
    /// Only the metrics endpoint.
    Metrics,
}

impl Role {
    fn org(self) -> &'static str {
        match self {
            Role::Admin => ADMIN_ORG,
            Role::Metrics => METRICS_ORG,
        }
    }
}

/// The role of a client certificate (DER), from its subject organization.
/// Only meaningful once the certificate has been verified against the CA.
pub fn role_of(cert_der: &[u8]) -> Option<Role> {
    use x509_parser::prelude::{FromDer, X509Certificate};
    let (_, cert) = X509Certificate::from_der(cert_der).ok()?;
    let mut orgs = cert.subject().iter_organization();
    let org = orgs.next()?.as_str().ok()?;
    if orgs.next().is_some() {
        return None;
    }
    [Role::Admin, Role::Metrics]
        .into_iter()
        .find(|r| r.org() == org)
}

#[derive(Debug, Clone)]
pub struct Pem {
    pub cert: String,
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct Bundle {
    pub ca: Pem,
    pub server: Pem,
    pub client: Pem,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Rcgen(#[from] rcgen::Error),
    #[error("certificate needs at least one server name")]
    NoServerNames,
}

fn validity(params: &mut CertificateParams, days: u32) {
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + Duration::days(days.into());
}

fn ca_params(days: u32) -> CertificateParams {
    let mut p = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, CA_COMMON_NAME);
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    validity(&mut p, days);
    p
}

/// The signer for a CA key created by [`generate`]. The issuer name is fixed, so
/// only the key is needed to sign more certificates later.
fn issuer(ca_key_pem: &str) -> Result<Issuer<'static, KeyPair>, Error> {
    Ok(Issuer::new(ca_params(1), KeyPair::from_pem(ca_key_pem)?))
}

fn leaf(
    name: &str,
    sans: Vec<String>,
    eku: ExtendedKeyUsagePurpose,
    org: Option<&str>,
    days: u32,
    ca_key_pem: &str,
) -> Result<Pem, Error> {
    let mut p = CertificateParams::new(sans)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    if let Some(o) = org {
        dn.push(DnType::OrganizationName, o);
    }
    p.distinguished_name = dn;
    p.is_ca = IsCa::ExplicitNoCa;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![eku];
    p.use_authority_key_identifier_extension = true;
    validity(&mut p, days);
    let key = KeyPair::generate()?;
    let cert = p.signed_by(&key, &issuer(ca_key_pem)?)?;
    Ok(Pem {
        cert: cert.pem(),
        key: key.serialize_pem(),
    })
}

/// Sign a server certificate valid for `names` (DNS names or IP addresses).
pub fn issue_server(ca_key_pem: &str, names: &[String], days: u32) -> Result<Pem, Error> {
    let first = names.first().ok_or(Error::NoServerNames)?;
    leaf(
        first,
        names.to_vec(),
        ExtendedKeyUsagePurpose::ServerAuth,
        None,
        days,
        ca_key_pem,
    )
}

/// Sign a client certificate for `role`.
pub fn issue_client(ca_key_pem: &str, name: &str, role: Role, days: u32) -> Result<Pem, Error> {
    leaf(
        name,
        Vec::new(),
        ExtendedKeyUsagePurpose::ClientAuth,
        Some(role.org()),
        days,
        ca_key_pem,
    )
}

/// A new CA plus one server and one admin client certificate.
pub fn generate(
    server_names: &[String],
    client_name: &str,
    ca_days: u32,
    leaf_days: u32,
) -> Result<Bundle, Error> {
    let key = KeyPair::generate()?;
    let cert = ca_params(ca_days).self_signed(&key)?;
    let ca = Pem {
        cert: cert.pem(),
        key: key.serialize_pem(),
    };
    Ok(Bundle {
        server: issue_server(&ca.key, server_names, leaf_days)?,
        client: issue_client(&ca.key, client_name, Role::Admin, leaf_days)?,
        ca,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_pem_bundle() {
        let b = generate(&["nas.lan".into(), "10.0.10.40".into()], "admin", 3650, 365).unwrap();
        for pem in [&b.ca, &b.server, &b.client] {
            assert!(pem.cert.starts_with("-----BEGIN CERTIFICATE-----"));
            assert!(pem.key.contains("PRIVATE KEY"));
        }
        assert_ne!(b.server.key, b.client.key);
        assert!(matches!(
            issue_server(&b.ca.key, &[], 1),
            Err(Error::NoServerNames)
        ));
    }

    fn der(pem: &str) -> Vec<u8> {
        use rustls_pki_types::CertificateDer;
        use rustls_pki_types::pem::PemObject;
        CertificateDer::from_pem_slice(pem.as_bytes())
            .unwrap()
            .to_vec()
    }

    #[test]
    fn roles_come_from_the_subject_organization() {
        let b = generate(&["nas.lan".into()], "admin", 30, 30).unwrap();
        assert_eq!(role_of(&der(&b.client.cert)), Some(Role::Admin));
        let m = issue_client(&b.ca.key, "prometheus", Role::Metrics, 30).unwrap();
        assert_eq!(role_of(&der(&m.cert)), Some(Role::Metrics));
        assert_eq!(role_of(&der(&b.server.cert)), None);
        assert_eq!(role_of(&der(&b.ca.cert)), None);
        assert_eq!(role_of(b"not a certificate"), None);
    }
}
