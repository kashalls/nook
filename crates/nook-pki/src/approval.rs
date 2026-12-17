//! Signed approvals. Before a host changes anything, an admin signs the exact
//! steps of the plan with their client key, for that host and for a few
//! minutes. The privileged helper checks the signature against the CA itself,
//! so whatever relays the request (nookd) can neither change what runs nor
//! approve anything on its own.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::ML_DSA_65_SIGNING;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, UnixTime};
use serde::{Deserialize, Serialize};

use crate::Role;

/// How long the approvals nookctl makes are valid.
pub const LIFETIME: Duration = Duration::from_secs(10 * 60);
/// The longest validity a host accepts, whatever an approval asks for.
pub const MAX_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// An admin's approval of one plan on one host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    /// SHA-256 of the plan's steps, hex.
    pub digest: String,
    /// The hostname of the host it is for.
    pub host: String,
    /// Unix seconds after which it is refused.
    pub not_after: u64,
    /// ML-DSA-65 signature over [`statement`] by the key of `cert`.
    #[serde(with = "hex_bytes")]
    pub signature: Vec<u8>,
    /// The signer's certificate, DER.
    #[serde(with = "hex_bytes")]
    pub cert: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("signing key: {0}")]
    Key(String),
    #[error("CA certificate: {0}")]
    Ca(String),
    #[error("could not sign")]
    Sign,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error(
        "the approval's certificate is not a valid client certificate from this host's CA: {0}"
    )]
    Certificate(String),
    #[error("approvals need an admin certificate")]
    NotAdmin,
    #[error("changes to provisioned volumes need a provision certificate")]
    NotProvision,
    #[error("the approval's signature does not match its certificate")]
    Signature,
    #[error("the approval is for host {approved}, not {this}")]
    WrongHost { approved: String, this: String },
    #[error("the approval expired; plan again")]
    Expired,
    #[error("the approval is valid for longer than this host allows")]
    TooLong,
    #[error(
        "the approval is for a different plan; the host or config changed since it was planned"
    )]
    Stale,
}

/// The bytes an approval signs.
/// What an admin approves to install image `version`. It holds only during the
/// boot `boot_id`, so an approval can't be replayed after the next reboot.
pub fn upgrade_digest(version: &str, boot_id: &str) -> String {
    action_digest(&format!("upgrade {version}\nboot {boot_id}\n"))
}

/// What an admin approves to reboot the host during the boot `boot_id`.
/// With `maintenance`, into maintenance mode.
pub fn reboot_digest(maintenance: bool, boot_id: &str) -> String {
    let what = if maintenance {
        "reboot into maintenance mode"
    } else {
        "reboot"
    };
    action_digest(&format!("{what}\nboot {boot_id}\n"))
}

/// What an admin approves to open a toolbox from `image`, which names a digest,
/// for `seconds` during the boot `boot_id`. Only they can use it.
pub fn toolbox_digest(image: &str, seconds: u64, boot_id: &str) -> String {
    action_digest(&format!(
        "open toolbox {image} for {seconds} seconds\nboot {boot_id}\n"
    ))
}

/// What an admin approves to `start`, `stop` or `restart` the workload `name`
/// during the boot `boot_id`.
pub fn workload_digest(verb: &str, name: &str, boot_id: &str) -> String {
    action_digest(&format!("{verb} workload {name}\nboot {boot_id}\n"))
}

/// What an admin approves to set the SMB password of the user `name` to the one
/// with this hash, or to remove it if that is empty, during the boot `boot_id`.
pub fn password_digest(name: &str, nt_hash: &str, boot_id: &str) -> String {
    action_digest(&format!(
        "set password of {name} to {nt_hash}\nboot {boot_id}\n"
    ))
}

/// What an admin approves to unlock the encrypted dataset `dataset` during the
/// boot `boot_id`. The key isn't part of it: only the right one does anything.
pub fn unlock_digest(dataset: &str, boot_id: &str) -> String {
    action_digest(&format!("unlock dataset {dataset}\nboot {boot_id}\n"))
}

/// What an admin approves to set the key that the machine `host` uses volumes
/// with, or to remove it if `key` is empty, during the boot `boot_id`.
pub fn nvme_key_digest(host: &str, key: &str, boot_id: &str) -> String {
    action_digest(&format!(
        "set nvme key of {host} to {key}\nboot {boot_id}\n"
    ))
}

/// What an admin approves to set the secret that the machine `initiator` uses
/// volumes with over iSCSI, or to remove it if `secret` is empty, during the
/// boot `boot_id`.
pub fn iscsi_secret_digest(initiator: &str, secret: &str, boot_id: &str) -> String {
    action_digest(&format!(
        "set iscsi secret of {initiator} to {secret}\nboot {boot_id}\n"
    ))
}

/// What a provisioner asks for a volume of its own, named without its parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Change {
    /// A dataset that holds at most `size` bytes of files.
    CreateFiles {
        name: String,
        size: u64,
    },
    /// A block device of `size` bytes.
    CreateBlock {
        name: String,
        size: u64,
        sparse: bool,
    },
    Grow {
        name: String,
        size: u64,
    },
    /// Let the machine `host` use a block device over NVMe.
    Publish {
        name: String,
        host: String,
    },
    Unpublish {
        name: String,
        host: String,
    },
    Destroy {
        name: String,
    },
}

impl Change {
    pub fn name(&self) -> &str {
        match self {
            Change::CreateFiles { name, .. }
            | Change::CreateBlock { name, .. }
            | Change::Grow { name, .. }
            | Change::Publish { name, .. }
            | Change::Unpublish { name, .. }
            | Change::Destroy { name } => name,
        }
    }
}

/// What a provisioner signs to have `change` made during the boot `boot_id`.
pub fn change_digest(change: &Change, boot_id: &str) -> String {
    let what = match change {
        Change::CreateFiles { name, size } => format!("create {name:?} of {size} for files"),
        Change::CreateBlock { name, size, sparse } => {
            let how = if *sparse { "sparse" } else { "reserved" };
            format!("create {name:?} of {size} as a {how} block device")
        }
        Change::Grow { name, size } => format!("grow {name:?} to {size}"),
        Change::Publish { name, host } => format!("publish {name:?} to {host:?}"),
        Change::Unpublish { name, host } => format!("unpublish {name:?} from {host:?}"),
        Change::Destroy { name } => format!("destroy {name:?}"),
    };
    action_digest(&format!("provisioned volume: {what}\nboot {boot_id}\n"))
}

fn action_digest(action: &str) -> String {
    let d = aws_lc_rs::digest::digest(
        &aws_lc_rs::digest::SHA256,
        format!("nook action v1\n{action}").as_bytes(),
    );
    hex::encode(d.as_ref())
}

pub fn statement(digest: &str, host: &str, not_after: u64) -> Vec<u8> {
    format!("nook approval v1\nhost {host}\nplan {digest}\nnot-after {not_after}\n").into_bytes()
}

/// Sign an approval of the plan with `digest` on `host`, valid until `not_after`
/// (Unix seconds). The caller's certificate is added by whoever receives it over TLS.
pub fn sign(key_pem: &str, digest: &str, host: &str, not_after: u64) -> Result<Vec<u8>, Error> {
    let key = crate::load_key(key_pem).map_err(Error::Key)?;
    let mut sig = vec![0; ML_DSA_65_SIGNING.signature_len()];
    let len = key
        .sign(&statement(digest, host, not_after), &mut sig)
        .map_err(|_| Error::Sign)?;
    sig.truncate(len);
    Ok(sig)
}

/// Unix seconds `after` from now.
pub fn deadline(after: Duration) -> u64 {
    (SystemTime::now() + after)
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Debug, Clone)]
enum HostName {
    Fixed(String),
    /// Read at each check, so a renamed host takes approvals for its new name.
    Current(fn() -> String),
}

/// Checks approvals for one host against its CA.
#[derive(Debug, Clone)]
pub struct Verifier {
    ca: Vec<u8>,
    host: HostName,
}

impl Verifier {
    pub fn new(ca_pem: &[u8], host: impl Into<String>) -> Result<Self, Error> {
        Self::with_host(ca_pem, HostName::Fixed(host.into()))
    }

    /// A verifier for whatever `current` names the host when each approval is checked.
    pub fn following(ca_pem: &[u8], current: fn() -> String) -> Result<Self, Error> {
        Self::with_host(ca_pem, HostName::Current(current))
    }

    fn with_host(ca_pem: &[u8], host: HostName) -> Result<Self, Error> {
        let ca = CertificateDer::from_pem_slice(ca_pem).map_err(|e| Error::Ca(e.to_string()))?;
        webpki::anchor_from_trusted_cert(&ca).map_err(|e| Error::Ca(e.to_string()))?;
        Ok(Self {
            ca: ca.to_vec(),
            host,
        })
    }

    pub fn host(&self) -> String {
        match &self.host {
            HostName::Fixed(h) => h.clone(),
            HostName::Current(f) => f(),
        }
    }

    /// Accept `a` as approval of the plan with `digest`, now. Returns the signer's name.
    pub fn verify(&self, a: &Approval, digest: &str, now: SystemTime) -> Result<String, Refused> {
        self.verify_role(a, Role::Admin, Refused::NotAdmin, digest, now)?;
        Ok(common_name(&a.cert).unwrap_or_default())
    }

    /// Accept `a` as a provisioner's own signature over the change with
    /// `digest`, now. Returns the provisioner's name.
    pub fn verify_provisioner(
        &self,
        a: &Approval,
        digest: &str,
        now: SystemTime,
    ) -> Result<String, Refused> {
        self.verify_role(a, Role::Provision, Refused::NotProvision, digest, now)?;
        crate::name_of(&a.cert).ok_or(Refused::NotProvision)
    }

    fn verify_role(
        &self,
        a: &Approval,
        role: Role,
        refused: Refused,
        digest: &str,
        now: SystemTime,
    ) -> Result<(), Refused> {
        let since_epoch = now.duration_since(UNIX_EPOCH).unwrap_or_default();
        let ca = CertificateDer::from(self.ca.as_slice());
        let anchor = webpki::anchor_from_trusted_cert(&ca)
            .map_err(|e| Refused::Certificate(e.to_string()))?;
        let cert = CertificateDer::from(a.cert.as_slice());
        let ee = webpki::EndEntityCert::try_from(&cert)
            .map_err(|e| Refused::Certificate(e.to_string()))?;
        ee.verify_for_usage(
            &[webpki::aws_lc_rs::ML_DSA_65],
            &[anchor],
            &[],
            UnixTime::since_unix_epoch(since_epoch),
            webpki::KeyUsage::client_auth(),
            None,
            None,
        )
        .map_err(|e| Refused::Certificate(e.to_string()))?;
        if crate::role_of(&a.cert) != Some(role) {
            return Err(refused);
        }
        ee.verify_signature(
            webpki::aws_lc_rs::ML_DSA_65,
            &statement(&a.digest, &a.host, a.not_after),
            &a.signature,
        )
        .map_err(|_| Refused::Signature)?;

        let this = self.host();
        if a.host != this {
            return Err(Refused::WrongHost {
                approved: a.host.clone(),
                this,
            });
        }
        let now = since_epoch.as_secs();
        if a.not_after < now {
            return Err(Refused::Expired);
        }
        if a.not_after > now + MAX_LIFETIME.as_secs() {
            return Err(Refused::TooLong);
        }
        if a.digest != digest {
            return Err(Refused::Stale);
        }
        Ok(())
    }
}

fn common_name(der: &[u8]) -> Option<String> {
    use x509_parser::prelude::{FromDer, X509Certificate};
    let (_, cert) = X509Certificate::from_der(der).ok()?;
    let cn = cert.subject().iter_common_name().next()?;
    cn.as_str().ok().map(str::to_string)
}

mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(b))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        hex::decode(String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{generate, issue_client};

    const DIGEST: &str = "4f2b0c3e9a7d1b6e5c8f0a2d4b6e8c1a3f5d7b9e0c2a4f6d8b1e3c5a7f9d0b2e";

    fn der(pem: &str) -> Vec<u8> {
        CertificateDer::from_pem_slice(pem.as_bytes())
            .unwrap()
            .to_vec()
    }

    fn approve(key: &str, cert: &str, host: &str, not_after: u64) -> Approval {
        Approval {
            digest: DIGEST.into(),
            host: host.into(),
            not_after,
            signature: sign(key, DIGEST, host, not_after).unwrap(),
            cert: der(cert),
        }
    }

    #[test]
    fn an_admins_approval_is_accepted_once_and_only_as_signed() {
        let b = generate(&["nas.lan".into()], "alice", 30, 30).unwrap();
        let v = Verifier::new(b.ca.cert.as_bytes(), "nas").unwrap();
        let now = SystemTime::now();
        let soon = deadline(LIFETIME);
        let a = approve(&b.client.key, &b.client.cert, "nas", soon);

        assert_eq!(v.verify(&a, DIGEST, now), Ok("alice".into()));
        let round_trip: Approval =
            serde_json::from_str(&serde_json::to_string(&a).unwrap()).unwrap();
        assert_eq!(round_trip, a);

        let other_plan = DIGEST.replace('4', "5");
        assert_eq!(v.verify(&a, &other_plan, now), Err(Refused::Stale));
        let mut forged = a.clone();
        forged.digest = other_plan.clone();
        assert_eq!(v.verify(&forged, &other_plan, now), Err(Refused::Signature));
        let mut forged = a.clone();
        forged.not_after += 1;
        assert_eq!(v.verify(&forged, DIGEST, now), Err(Refused::Signature));

        let later = now + LIFETIME + Duration::from_secs(5);
        assert_eq!(v.verify(&a, DIGEST, later), Err(Refused::Expired));
        let far = approve(
            &b.client.key,
            &b.client.cert,
            "nas",
            deadline(MAX_LIFETIME * 2),
        );
        assert_eq!(v.verify(&far, DIGEST, now), Err(Refused::TooLong));
        let elsewhere = approve(&b.client.key, &b.client.cert, "other", soon);
        assert!(matches!(
            v.verify(&elsewhere, DIGEST, now),
            Err(Refused::WrongHost { .. })
        ));
    }

    #[test]
    fn a_provisioner_signs_its_changes_and_nothing_else() {
        let b = generate(&["nas.lan".into()], "alice", 30, 30).unwrap();
        let v = Verifier::new(b.ca.cert.as_bytes(), "nas").unwrap();
        let now = SystemTime::now();
        let soon = deadline(LIFETIME);
        let k8s = issue_client(&b.ca.key, "k8s", Role::Provision, 30).unwrap();
        let a = approve(&k8s.key, &k8s.cert, "nas", soon);
        assert_eq!(v.verify_provisioner(&a, DIGEST, now), Ok("k8s".into()));
        assert_eq!(v.verify(&a, DIGEST, now), Err(Refused::NotAdmin));
        let admin = approve(&b.client.key, &b.client.cert, "nas", soon);
        assert_eq!(
            v.verify_provisioner(&admin, DIGEST, now),
            Err(Refused::NotProvision)
        );

        let name = || "a".to_string();
        let host = || "nqn.a".to_string();
        let changes = [
            Change::CreateFiles {
                name: name(),
                size: 1,
            },
            Change::CreateBlock {
                name: name(),
                size: 1,
                sparse: false,
            },
            Change::CreateBlock {
                name: name(),
                size: 1,
                sparse: true,
            },
            Change::Grow {
                name: name(),
                size: 1,
            },
            Change::Publish {
                name: name(),
                host: host(),
            },
            Change::Unpublish {
                name: name(),
                host: host(),
            },
            Change::Destroy { name: name() },
        ];
        let digests: std::collections::BTreeSet<_> =
            changes.iter().map(|c| change_digest(c, "boot")).collect();
        assert_eq!(digests.len(), changes.len());
        assert!(!digests.contains(&change_digest(&changes[0], "next")));
    }

    #[test]
    fn only_admin_certificates_from_this_ca_can_approve() {
        let b = generate(&["nas.lan".into()], "alice", 30, 30).unwrap();
        let v = Verifier::new(b.ca.cert.as_bytes(), "nas").unwrap();
        let now = SystemTime::now();
        let soon = deadline(LIFETIME);

        let viewer = issue_client(&b.ca.key, "viewer", Role::Read, 30).unwrap();
        let a = approve(&viewer.key, &viewer.cert, "nas", soon);
        assert_eq!(v.verify(&a, DIGEST, now), Err(Refused::NotAdmin));

        let other = generate(&["nas.lan".into()], "mallory", 30, 30).unwrap();
        let a = approve(&other.client.key, &other.client.cert, "nas", soon);
        assert!(matches!(
            v.verify(&a, DIGEST, now),
            Err(Refused::Certificate(_))
        ));

        let a = approve(&b.server.key, &b.server.cert, "nas", soon);
        assert!(matches!(
            v.verify(&a, DIGEST, now),
            Err(Refused::Certificate(_))
        ));

        let mut swapped = approve(&other.client.key, &other.client.cert, "nas", soon);
        swapped.cert = der(&b.client.cert);
        assert_eq!(v.verify(&swapped, DIGEST, now), Err(Refused::Signature));
    }
}
