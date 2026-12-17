//! Volumes offered over iSCSI, whose target is part of the kernel, to machines
//! that can't use NVMe/TCP.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use base64::prelude::BASE64_URL_SAFE;
use serde::{Deserialize, Serialize};

use crate::Config;
use crate::nvme::volume_uuid;
use crate::validate::Errs;

/// Where the target listens, the port registered for it.
pub const ISCSI_PORT: u16 = 3260;

const PREFIX: &str = "iqn.2026-12.io.github.kashalls:nook";
/// How long a qualified name can be.
const MAX_IQN: usize = 223;

/// A volume that other machines can use as a disk of theirs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct IscsiShare {
    pub volume: String,
    /// The qualified names of those machines.
    pub initiators: Vec<String>,
}

/// A share under the name the machines connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IscsiTarget {
    pub iqn: String,
    pub volume: String,
    pub initiators: Vec<String>,
}

/// What `nook-target` sets the kernel's target up from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IscsiDevice {
    #[serde(flatten)]
    pub target: IscsiTarget,
    /// The volume's GUID, which its identity on the network comes from.
    pub guid: u64,
}

impl IscsiDevice {
    pub fn uuid(&self) -> String {
        volume_uuid(self.guid)
    }
}

/// The secrets machines prove who they are with, by qualified name.
pub type IscsiSecrets = BTreeMap<String, IscsiSecret>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IscsiSecret {
    pub secret: String,
    /// Unix seconds.
    pub set_at: u64,
}

/// Where `nook-helper` leaves them for `nook-target`, below `/`.
pub const ISCSI_DEVICES: &str = "etc/nook/iscsi.json";
pub const ISCSI_SECRETS: &str = "etc/nook/iscsi-secrets.json";

/// A secret with these bytes, or none if the kernel would take it for something
/// else. It is as long as Windows allows, and as strong as the standard asks.
pub fn iscsi_secret(bytes: &[u8; 12]) -> Option<String> {
    Some(BASE64_URL_SAFE.encode(bytes)).filter(|s| valid_iscsi_secret(s))
}

/// Whether `secret` has the form of one. `NULL` is how the kernel is told that
/// there is none.
pub fn valid_iscsi_secret(secret: &str) -> bool {
    secret.len() == 16
        && !secret.starts_with("NULL")
        && (secret.bytes()).all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// Whether `name` is a qualified name that a machine can have. The kernel makes
/// the letters of a machine's name small before it looks for it.
pub fn valid_initiator(name: &str) -> bool {
    name.len() <= MAX_IQN
        && ["iqn.", "eui.", "naa."]
            .iter()
            .any(|p| (name.strip_prefix(p)).is_some_and(|rest| !rest.is_empty()))
        && (name.bytes())
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._:-".contains(&b))
}

/// The qualified name of `volume` on the host named `host`. Those have only
/// small letters, digits, and `-`, `.` and `:`.
pub fn iscsi_name(host: &str, volume: &str) -> String {
    let part = |s: &str| -> String {
        (s.chars())
            .map(|c| match c.to_ascii_lowercase() {
                '/' => ':',
                c if c.is_ascii_alphanumeric() || ".:-".contains(c) => c,
                _ => '-',
            })
            .collect()
    };
    format!("{PREFIX}:{}:{}", part(host), part(volume))
}

impl Config {
    /// What `shares.iscsi` offers, by the names that this host gives it.
    pub fn iscsi_targets(&self) -> Vec<IscsiTarget> {
        let host = self.host.hostname.as_deref().unwrap_or_default();
        self.shares
            .iscsi
            .iter()
            .map(|s| IscsiTarget {
                iqn: iscsi_name(host, &s.volume),
                volume: s.volume.clone(),
                initiators: s.initiators.clone(),
            })
            .collect()
    }
}

pub(crate) fn validate(cfg: &Config, e: &mut Errs) {
    if !cfg.shares.iscsi.is_empty() && cfg.host.hostname.is_none() {
        e.push(
            "shares.iscsi",
            "needs host.hostname, which is part of the shares' names",
        );
    }
    let mut seen = BTreeSet::new();
    for (i, (share, target)) in (cfg.shares.iscsi.iter().zip(cfg.iscsi_targets())).enumerate() {
        let p = format!("shares.iscsi[{i}]");
        let volume = format!("{p}.volume");
        if !cfg.storage.volumes.iter().any(|v| v.name == share.volume) {
            e.push(
                &volume,
                format!("{:?} is not in storage.volumes", share.volume),
            );
        } else if target.iqn.len() > MAX_IQN {
            e.push(
                &volume,
                format!(
                    "with the hostname, {:?} is too long to be shared",
                    share.volume
                ),
            );
        }
        if cfg.shares.nvme.iter().any(|n| n.volume == share.volume) {
            e.push(
                &volume,
                format!("{} is in shares.nvme too; use one of them", share.volume),
            );
        }
        if !seen.insert(target.iqn) {
            e.push(
                &volume,
                format!(
                    "{} is shared twice, or under the name of another",
                    share.volume
                ),
            );
        }
        let p = format!("{p}.initiators");
        if share.initiators.is_empty() {
            e.push(&p, "no initiators");
        }
        let mut names = BTreeSet::new();
        for name in &share.initiators {
            if !valid_initiator(name) {
                e.push(
                    &p,
                    format!("{name:?} is not the IQN of a machine, in small letters"),
                );
            } else if !names.insert(name) {
                e.push(&p, format!("duplicate initiator {name:?}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_fit_every_initiator() {
        let secret = iscsi_secret(&[0xfb; 12]).unwrap();
        assert_eq!(secret, "-_v7-_v7-_v7-_v7");
        assert!(!valid_iscsi_secret("short") && !valid_iscsi_secret("with a space in!"));
        // What encodes to "NULL...".
        assert_eq!(
            iscsi_secret(&[0x35, 0x42, 0xcb, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            None
        );
    }

    #[test]
    fn names_are_qualified_names() {
        assert_eq!(
            iscsi_name("NAS", "tank/vm/Win_11"),
            "iqn.2026-12.io.github.kashalls:nook:nas:tank:vm:win-11"
        );
        assert!(valid_initiator("iqn.1991-05.com.microsoft:desktop-1"));
        for bad in [
            "",
            "iqn.",
            "iqn.2026-12.x:PC",
            "nqn.x",
            "iqn.a/b",
            "iqn.a b",
        ] {
            assert!(!valid_initiator(bad), "{bad}");
        }
    }

    #[test]
    fn shares_are_checked() {
        let check = |shares: &str| {
            let yaml = format!(
                "version: v1alpha1\nhost: {{ hostname: nas }}\nstorage:\n  pools: [ {{ name: tank, mode: import, guid: \"1\" }} ]\n  volumes:\n    - {{ name: tank/a_b, size: 1G }}\n    - {{ name: tank/a-b, size: 1G }}\nshares:\n{shares}"
            );
            match Config::from_yaml(&yaml) {
                Ok(_) => String::new(),
                Err(e) => e.to_string(),
            }
        };
        let one = "  iscsi:\n    - { volume: tank/a_b, initiators: [\"iqn.x:pc\"] }\n";
        assert_eq!(check(one), "");
        for (shares, problem) in [
            (
                "  iscsi: [ { volume: tank/c, initiators: [\"iqn.x:pc\"] } ]\n".into(),
                "not in storage.volumes",
            ),
            (
                format!("{one}    - {{ volume: tank/a-b, initiators: [\"iqn.x:pc\"] }}\n"),
                "under the name of another",
            ),
            (
                format!("{one}  nvme: [ {{ volume: tank/a_b, hosts: [nqn.x] }} ]\n"),
                "in shares.nvme too",
            ),
            (
                "  iscsi: [ { volume: tank/a_b, initiators: [] } ]\n".into(),
                "no initiators",
            ),
            (
                "  iscsi: [ { volume: tank/a_b, initiators: [\"iqn.x:PC\"] } ]\n".into(),
                "in small letters",
            ),
        ] {
            assert!(
                check(&shares).contains(problem),
                "{problem}: {}",
                check(&shares)
            );
        }
    }
}
