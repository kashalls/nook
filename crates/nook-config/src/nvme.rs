//! Volumes offered over NVMe/TCP, whose target is part of the kernel.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::Config;
use crate::validate::Errs;

/// Where the target listens, the port registered for NVMe over fabrics.
pub const NVME_PORT: u16 = 4420;

const PREFIX: &str = "nqn.2026-12.io.github.kashalls:nook";
/// How long a qualified name can be.
const MAX_NQN: usize = 223;
const DISCOVERY: &str = "nqn.2014-08.org.nvmexpress.discovery";

/// A volume that other machines can use as a disk of theirs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NvmeShare {
    pub volume: String,
    /// The qualified names of those machines, as in their `/etc/nvme/hostnqn`.
    pub hosts: Vec<String>,
}

/// A share under the name the machines connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeTarget {
    pub nqn: String,
    pub volume: String,
    pub hosts: Vec<String>,
}

/// What `nook-target` sets the kernel's target up from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeDevice {
    #[serde(flatten)]
    pub target: NvmeTarget,
    /// The volume's GUID, which its identity on the network comes from.
    pub guid: u64,
}

impl NvmeDevice {
    pub fn serial(&self) -> String {
        format!("{:016x}", self.guid)
    }

    pub fn uuid(&self) -> String {
        volume_uuid(self.guid)
    }
}

/// Stays the same for as long as the volume exists, because machines find their
/// disk by it.
pub(crate) fn volume_uuid(guid: u64) -> String {
    let hash = Sha256::digest(format!("nook volume {guid}"));
    let mut b: [u8; 16] = hash[..16].try_into().expect("16 bytes");
    b[6] = b[6] & 0x0f | 0x80;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex::encode(b);
    [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]].join("-")
}

/// The secrets machines prove who they are with, by qualified name.
pub type NvmeKeys = BTreeMap<String, NvmeKey>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeKey {
    pub key: String,
    /// Unix seconds.
    pub set_at: u64,
}

/// Where `nook-helper` leaves them for `nook-target`, below `/`.
pub const NVME_DEVICES: &str = "etc/nook/nvme.json";
/// Those that provisioners let a machine use.
pub const NVME_PROVISIONED: &str = "etc/nook/nvme-provisioned.json";
pub const NVME_KEYS: &str = "etc/nook/nvme-keys.json";

/// The key with these bytes as NVMe writes it: they and their CRC-32, in base64.
pub fn nvme_key(bytes: &[u8; 32]) -> String {
    let crc = !bytes.iter().fold(!0u32, |crc, b| {
        (0..8).fold(crc ^ u32::from(*b), |c, _| {
            (c >> 1) ^ (0xedb8_8320 & (c & 1).wrapping_neg())
        })
    });
    let all = [&bytes[..], &crc.to_le_bytes()].concat();
    format!("DHHC-1:00:{}:", BASE64_STANDARD.encode(all))
}

/// Whether `key` has the form of one with 32 bytes: those and their CRC-32, in
/// base64.
pub fn valid_nvme_key(key: &str) -> bool {
    key.strip_prefix("DHHC-1:00:")
        .and_then(|k| k.strip_suffix(':'))
        .is_some_and(|k| {
            k.len() == 48
                && k.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+/".contains(&b))
        })
}

/// Whether `name` is a qualified name that a machine can have.
pub fn valid_host_nqn(name: &str) -> bool {
    name.len() <= MAX_NQN
        && name.starts_with("nqn.")
        && name != DISCOVERY
        && (name.bytes()).all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

/// The qualified name of `volume` on the host named `host`.
pub fn nvme_name(host: &str, volume: &str) -> String {
    format!("{PREFIX}:{host}:{}", volume.replace('/', ":"))
}

/// The volume that a name from [`nvme_name`] is for, with `:` for every `/`.
pub fn nvme_volume(nqn: &str) -> Option<&str> {
    let (_host, volume) = nqn
        .strip_prefix(PREFIX)?
        .strip_prefix(':')?
        .split_once(':')?;
    Some(volume)
}

impl Config {
    /// What `shares.nvme` offers, by the names that this host gives it.
    pub fn nvme_targets(&self) -> Vec<NvmeTarget> {
        let host = self.host.hostname.as_deref().unwrap_or_default();
        self.shares
            .nvme
            .iter()
            .map(|s| NvmeTarget {
                nqn: nvme_name(host, &s.volume),
                volume: s.volume.clone(),
                hosts: s.hosts.clone(),
            })
            .collect()
    }
}

/// Check the machines in `path`.
fn validate_hosts(path: &str, hosts: &[String], e: &mut Errs) {
    let mut seen = BTreeSet::new();
    for h in hosts {
        if !valid_host_nqn(h) {
            e.push(
                path,
                format!("{h:?} is not the NQN of a machine, as in its /etc/nvme/hostnqn"),
            );
        } else if !seen.insert(h) {
            e.push(path, format!("duplicate host {h:?}"));
        }
    }
}

pub(crate) fn validate(cfg: &Config, e: &mut Errs) {
    let provisioners = cfg.storage.provisioning.iter().enumerate();
    for (i, p) in provisioners.filter(|(_, p)| !p.hosts.is_empty()) {
        let path = format!("storage.provisioning[{i}].hosts");
        if cfg.host.hostname.is_none() {
            e.push(
                &path,
                "needs host.hostname, which is part of volumes' names",
            );
        }
        validate_hosts(&path, &p.hosts, e);
    }
    if !cfg.shares.nvme.is_empty() && cfg.host.hostname.is_none() {
        e.push(
            "shares.nvme",
            "needs host.hostname, which is part of the shares' names",
        );
    }
    let mut seen = BTreeSet::new();
    for (i, (share, target)) in (cfg.shares.nvme.iter().zip(cfg.nvme_targets())).enumerate() {
        let p = format!("shares.nvme[{i}]");
        if !cfg.storage.volumes.iter().any(|v| v.name == share.volume) {
            e.push(
                format!("{p}.volume"),
                format!("{:?} is not in storage.volumes", share.volume),
            );
        } else if target.nqn.len() > MAX_NQN {
            e.push(
                format!("{p}.volume"),
                format!(
                    "with the hostname, {:?} is too long to be shared",
                    share.volume
                ),
            );
        }
        if !seen.insert(target.nqn) {
            e.push(
                format!("{p}.volume"),
                format!(
                    "{} is shared twice, or under the name of another",
                    share.volume
                ),
            );
        }
        if share.hosts.is_empty() {
            e.push(format!("{p}.hosts"), "no hosts");
        }
        validate_hosts(&format!("{p}.hosts"), &share.hosts, e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARE: &str = r#"
version: v1alpha1
host: { hostname: nas }
storage:
  pools: [ { name: tank, mode: import, guid: "1" } ]
  volumes: [ { name: tank/vm/a, size: 10G }, { name: "tank/vm:a", size: 10G } ]
shares:
  nvme:
    - { volume: tank/vm/a, hosts: [ "nqn.2014-08.org.nvmexpress:uuid:0c1a" ] }
"#;

    #[test]
    fn rules() {
        let cfg = Config::from_yaml(SHARE).unwrap();
        assert_eq!(
            cfg.nvme_targets()[0].nqn,
            "nqn.2026-12.io.github.kashalls:nook:nas:tank:vm:a"
        );
        let nqn = "\"nqn.2014-08.org.nvmexpress:uuid:0c1a\"";
        let long = format!("\"nqn.{}\"", "a".repeat(220));
        for (from, to, needle) in [
            ("{ hostname: nas }", "{}", "needs host.hostname"),
            (
                "volume: tank/vm/a",
                "volume: tank/b",
                "not in storage.volumes",
            ),
            (
                "shares:",
                "workloads: [ { name: a, image: \"a.b/c:1\", ports: [ { host: 4420, container: 1 } ] } ]\nshares:",
                "already used by NVMe",
            ),
            (nqn, "", "no hosts"),
            (nqn, "nas", "not the NQN"),
            (nqn, "\"nqn.a/b\"", "not the NQN"),
            (nqn, &long, "not the NQN"),
            (nqn, "nqn.2014-08.org.nvmexpress.discovery", "not the NQN"),
            (nqn, "nqn.a, nqn.a", "duplicate host"),
            (
                "    - { volume: tank/vm/a",
                "    - { volume: \"tank/vm:a\", hosts: [nqn.a] }\n    - { volume: tank/vm/a",
                "name of another",
            ),
        ] {
            assert!(SHARE.contains(from), "{from}");
            let e = Config::from_yaml(&SHARE.replace(from, to)).unwrap_err();
            assert!(e.to_string().contains(needle), "{to}: {e}");
        }
    }

    #[test]
    fn keys() {
        // With the CRC-32 as zlib has it.
        let key = nvme_key(&std::array::from_fn(|i| i as u8));
        assert_eq!(
            key,
            "DHHC-1:00:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh+KfiaR:"
        );
        assert!(valid_nvme_key(&key));
        let key = format!("DHHC-1:00:{}:", "a+/9".repeat(12));
        assert!(valid_nvme_key(&key));
        for bad in [
            "",
            &key[1..],
            &key[..key.len() - 1],
            &key.replace("a+", "a\n"),
            &key.replace(":00:", ":01:"),
        ] {
            assert!(!valid_nvme_key(bad), "{bad}");
        }
    }

    #[test]
    fn identity_comes_from_the_guid() {
        let d = NvmeDevice {
            target: Config::from_yaml(SHARE).unwrap().nvme_targets().remove(0),
            guid: 0x1234,
        };
        assert_eq!(d.serial(), "0000000000001234");
        let uuid = d.uuid();
        assert_eq!((uuid.len(), &uuid[14..15]), (36, "8"), "{uuid}");
        assert_eq!(uuid, d.clone().uuid());
        assert_ne!(
            uuid,
            NvmeDevice {
                guid: 1,
                ..d.clone()
            }
            .uuid()
        );
        let json = serde_yaml_ng::to_string(&d).unwrap();
        assert_eq!(serde_yaml_ng::from_str::<NvmeDevice>(&json).unwrap(), d);
    }
}
