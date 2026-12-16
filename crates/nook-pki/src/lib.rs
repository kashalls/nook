//! A minimal PKI for the host API: one CA that signs the host's server
//! certificate and client certificates. Every key is ML-DSA-65 (FIPS 204), a
//! post-quantum signature scheme. A client certificate's role is its subject
//! organization.

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PKCS_ML_DSA_65, PublicKeyData,
    SignatureAlgorithm, SigningKey,
};
use rustls_pki_types::PrivatePkcs8KeyDer;
use rustls_pki_types::pem::PemObject;
use time::{Duration, OffsetDateTime};

pub mod approval;

pub const CA_COMMON_NAME: &str = "nook ca";
pub const ADMIN_ORG: &str = "nook:admin";
pub const READ_ORG: &str = "nook:read";
pub const METRICS_ORG: &str = "nook:metrics";

/// What a client certificate may do. Each role can do everything the ones
/// below it can.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// Only the metrics endpoint.
    Metrics,
    /// Every read-only API call, including plans, but not apply.
    Read,
    /// The full API, including changes to disks and pools.
    Admin,
}

impl Role {
    fn org(self) -> &'static str {
        match self {
            Role::Admin => ADMIN_ORG,
            Role::Read => READ_ORG,
            Role::Metrics => METRICS_ORG,
        }
    }

    /// Whether this role is allowed what `needed` is allowed.
    pub fn allows(self, needed: Role) -> bool {
        self >= needed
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
    [Role::Admin, Role::Read, Role::Metrics]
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
    #[error("CA key: {0}")]
    CaKey(String),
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

fn new_key() -> Result<KeyPair, Error> {
    Ok(KeyPair::generate_for(&PKCS_ML_DSA_65)?)
}

/// An ML-DSA-65 key read back from PEM, which rcgen can't do itself.
struct MlDsaKey(PqdsaKeyPair);

impl PublicKeyData for MlDsaKey {
    fn der_bytes(&self) -> &[u8] {
        self.0.public_key().as_ref()
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ML_DSA_65
    }
}

impl SigningKey for MlDsaKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut sig = vec![0; ML_DSA_65_SIGNING.signature_len()];
        let len = self
            .0
            .sign(msg, &mut sig)
            .map_err(|_| rcgen::Error::RemoteKeyError)?;
        sig.truncate(len);
        Ok(sig)
    }
}

/// The signer for a CA key created by [`generate`]. The issuer name is fixed, so
/// only the key is needed to sign more certificates later.
fn issuer(ca_key_pem: &str) -> Result<Issuer<'static, MlDsaKey>, Error> {
    let key = load_key(ca_key_pem).map_err(Error::CaKey)?;
    Ok(Issuer::new(ca_params(1), MlDsaKey(key)))
}

fn load_key(pem: &str) -> Result<PqdsaKeyPair, String> {
    let der = PrivatePkcs8KeyDer::from_pem_slice(pem.as_bytes()).map_err(|e| e.to_string())?;
    PqdsaKeyPair::from_pkcs8(&ML_DSA_65_SIGNING, der.secret_pkcs8_der())
        .map_err(|e| format!("not an ML-DSA-65 key: {e}"))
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
    let key = new_key()?;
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

/// A request for another CA to sign a certificate for `host`, and its key: the
/// one in `key_pem`, or a new one. It's ECDSA P-256, since what such a
/// certificate is shown to isn't Nook's and rarely knows ML-DSA.
pub fn request(host: &str, key_pem: Option<&str>) -> Result<(String, String), Error> {
    let key = match key_pem {
        Some(pem) => KeyPair::from_pem(pem)?,
        None => KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?,
    };
    let mut p = CertificateParams::new([host.to_string()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, host);
    p.distinguished_name = dn;
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    Ok((p.serialize_request(&key)?.pem()?, key.serialize_pem()))
}

/// A new CA plus one server and one admin client certificate.
pub fn generate(
    server_names: &[String],
    client_name: &str,
    ca_days: u32,
    leaf_days: u32,
) -> Result<Bundle, Error> {
    let key = new_key()?;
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

/// Check that `cert_pem` is a server certificate from the CA in `ca_pem`,
/// valid now, and that `key_pem` is its key. Returns the names it's valid for.
pub fn check_server(ca_pem: &str, cert_pem: &str, key_pem: &str) -> Result<Vec<String>, String> {
    use rustls_pki_types::{CertificateDer, UnixTime};
    use x509_parser::extensions::GeneralName;
    use x509_parser::prelude::{FromDer, X509Certificate};

    let ca = CertificateDer::from_pem_slice(ca_pem.as_bytes()).map_err(|e| format!("CA: {e}"))?;
    let anchor = webpki::anchor_from_trusted_cert(&ca).map_err(|e| format!("CA: {e}"))?;
    let der = CertificateDer::from_pem_slice(cert_pem.as_bytes())
        .map_err(|e| format!("server certificate: {e}"))?;
    let invalid =
        |e: webpki::Error| format!("server certificate isn't a valid one from this CA: {e}");
    let ee = webpki::EndEntityCert::try_from(&der).map_err(invalid)?;
    ee.verify_for_usage(
        &[webpki::aws_lc_rs::ML_DSA_65],
        &[anchor],
        &[],
        UnixTime::now(),
        webpki::KeyUsage::server_auth(),
        None,
        None,
    )
    .map_err(invalid)?;
    let key = load_key(key_pem).map_err(|e| format!("server key: {e}"))?;
    let (_, cert) =
        X509Certificate::from_der(&der).map_err(|e| format!("server certificate: {e}"))?;
    if cert.public_key().subject_public_key.data.as_ref() != key.public_key().as_ref() {
        return Err("the server key doesn't belong to the server certificate".into());
    }
    let mut names = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for n in &san.value.general_names {
            match n {
                GeneralName::DNSName(d) => names.push(d.to_string()),
                GeneralName::IPAddress(ip) => match <[u8; 4]>::try_from(*ip) {
                    Ok(v4) => names.push(std::net::Ipv4Addr::from(v4).to_string()),
                    Err(_) => {
                        if let Ok(v6) = <[u8; 16]>::try_from(*ip) {
                            names.push(std::net::Ipv6Addr::from(v6).to_string());
                        }
                    }
                },
                _ => {}
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_names_the_host_and_keeps_its_key() {
        use x509_parser::certification_request::X509CertificationRequest;
        use x509_parser::prelude::FromDer;

        let (first, key) = request("nas", None).unwrap();
        let (again, same) = request("nas2", Some(&key)).unwrap();
        assert_eq!(key, same);
        let subject = |pem: &str| {
            let der =
                rustls_pki_types::CertificateSigningRequestDer::from_pem_slice(pem.as_bytes())
                    .unwrap();
            let (_, r) = X509CertificationRequest::from_der(&der).unwrap();
            let info = r.certification_request_info;
            let point = info.subject_pki.subject_public_key.data.to_vec();
            (info.subject.to_string(), point)
        };
        let ((a, point), (b, point2)) = (subject(&first), subject(&again));
        assert_eq!((&a[..], &b[..]), ("CN=nas", "CN=nas2"));
        assert_eq!(point, point2);
    }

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
    fn server_certificates_are_checked_against_their_ca_and_key() {
        let b = generate(&["nas.lan".into(), "10.0.10.40".into()], "admin", 30, 30).unwrap();
        assert_eq!(
            check_server(&b.ca.cert, &b.server.cert, &b.server.key).unwrap(),
            ["nas.lan", "10.0.10.40"]
        );
        let other = generate(&["nas.lan".into()], "admin", 30, 30).unwrap();
        let err = check_server(&other.ca.cert, &b.server.cert, &b.server.key).unwrap_err();
        assert!(err.contains("isn't a valid one from this CA"), "{err}");
        let err = check_server(&b.ca.cert, &b.server.cert, &other.server.key).unwrap_err();
        assert!(err.contains("doesn't belong"), "{err}");
        let err = check_server(&b.ca.cert, &b.client.cert, &b.client.key).unwrap_err();
        assert!(err.contains("isn't a valid one"), "{err}");
    }

    #[test]
    fn roles_come_from_the_subject_organization() {
        let b = generate(&["nas.lan".into()], "admin", 30, 30).unwrap();
        assert_eq!(role_of(&der(&b.client.cert)), Some(Role::Admin));
        let m = issue_client(&b.ca.key, "prometheus", Role::Metrics, 30).unwrap();
        assert_eq!(role_of(&der(&m.cert)), Some(Role::Metrics));
        let r = issue_client(&b.ca.key, "viewer", Role::Read, 30).unwrap();
        assert_eq!(role_of(&der(&r.cert)), Some(Role::Read));
        assert_eq!(role_of(&der(&b.server.cert)), None);
        assert_eq!(role_of(&der(&b.ca.cert)), None);
        assert_eq!(role_of(b"not a certificate"), None);
    }

    #[test]
    fn roles_are_ordered() {
        assert!(Role::Admin.allows(Role::Read));
        assert!(Role::Read.allows(Role::Metrics));
        assert!(!Role::Read.allows(Role::Admin));
        assert!(!Role::Metrics.allows(Role::Read));
    }

    #[test]
    fn every_certificate_is_ml_dsa_65() {
        use x509_parser::prelude::{FromDer, X509Certificate};
        const ML_DSA_65_OID: &str = "2.16.840.1.101.3.4.3.18";
        let b = generate(&["nas.lan".into()], "admin", 30, 30).unwrap();
        let extra = issue_client(&b.ca.key, "viewer", Role::Read, 30).unwrap();
        for pem in [&b.ca, &b.server, &b.client, &extra] {
            let der = der(&pem.cert);
            let (_, cert) = X509Certificate::from_der(&der).unwrap();
            assert_eq!(
                cert.signature_algorithm.algorithm.to_id_string(),
                ML_DSA_65_OID
            );
            assert_eq!(
                cert.public_key().algorithm.algorithm.to_id_string(),
                ML_DSA_65_OID
            );
        }
    }

    #[test]
    fn non_ml_dsa_ca_keys_are_refused() {
        let ec = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let err = issue_client(&ec.serialize_pem(), "x", Role::Admin, 1).unwrap_err();
        assert!(err.to_string().contains("not an ML-DSA-65 key"), "{err}");
    }
}
