//! Nook host configuration: the single declarative document applied to a host.

mod image;
mod iscsi;
mod nvme;
pub mod props;
mod toolbox;
mod validate;
mod workload;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use image::{Digest, GithubWorkflow, ImageError, PublicKey, Reference, SignedBy};
pub use iscsi::{
    ISCSI_DEVICES, ISCSI_PORT, ISCSI_SECRETS, IscsiDevice, IscsiSecret, IscsiSecrets, IscsiShare,
    IscsiTarget, iscsi_name, iscsi_secret, valid_initiator, valid_iscsi_secret,
};
pub use nvme::{
    NVME_DEVICES, NVME_KEYS, NVME_PORT, NVME_PROVISIONED, NvmeDevice, NvmeKey, NvmeKeys, NvmeShare,
    NvmeTarget, nvme_key, nvme_name, nvme_volume, valid_host_nqn, valid_nvme_key,
};
pub use toolbox::{
    TOOLBOX, TOOLBOX_IMAGE, TOOLBOX_MAX, TOOLBOX_SESSION, TOOLBOX_SOCKET, ToolboxSession,
    toolbox_image,
};
pub use validate::{
    ValidationError, valid_account_name, valid_dataset_name, valid_label, validate,
};
pub use workload::{
    Account, Binding, Capability, Deployment, Device, DeviceKind, FileOwner, ID_BASE, NEXT,
    PASSWORD_FILE, Password, Passwords, Port, Previous, Protocol, SHARES_FILE, Share, WantedImage,
    Workload, WorkloadNetwork, device_kind, gpu_address, gpu_at,
};

pub const VERSION: &str = "v1alpha1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    pub version: String,
    #[serde(default)]
    pub host: Host,
    #[serde(default)]
    pub identity: Identity,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub shares: Shares,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workloads: Vec<Workload>,
}

/// What the host shares itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Shares {
    #[serde(default)]
    pub nfs: Vec<NfsExport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nvme: Vec<NvmeShare>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub iscsi: Vec<IscsiShare>,
}

/// A dataset exported over NFS by the kernel server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NfsExport {
    pub dataset: String,
    /// Export the datasets below it too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub children: bool,
    pub clients: Vec<NfsClient>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NfsClient {
    /// An address, a CIDR range, a host name or wildcard, or `*` for anyone.
    pub hosts: String,
    #[serde(default)]
    pub access: Access,
    #[serde(default)]
    pub squash: Squash,
    /// Accept requests from ports above 1024, as macOS and clients behind NAT send.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insecure: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    #[default]
    Ro,
    Rw,
}

/// Which clients' users are mapped to the anonymous user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Squash {
    None,
    /// Only root: the NFS server's usual default.
    #[default]
    Root,
    All,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Host {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default)]
    pub network: Network,
    #[serde(default)]
    pub logging: Logging,
}

/// Where to send the host's journal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Logging {
    #[serde(default)]
    pub destinations: Vec<LogDestination>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LogDestination {
    /// `tcp://host:port`, or `tls://host:port` to encrypt.
    pub endpoint: String,
    pub format: LogFormat,
    /// PEM certificates of the CAs a `tls` server's certificate must chain to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca: Option<String>,
    /// The host's own certificate for a `tls` server that asks for one, in PEM,
    /// and any between it and its CA. The host keeps the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LogFormat {
    /// Syslog (RFC 5424), framed by octet counting (RFC 6587).
    #[serde(rename = "rfc5424")]
    Rfc5424,
    /// One JSON object per line.
    #[serde(rename = "json_lines")]
    JsonLines,
}

impl LogDestination {
    /// Whether to use TLS, the host and the port, from `endpoint`.
    pub fn parts(&self) -> Result<(bool, &str, u16), String> {
        let (tls, rest) = if let Some(r) = self.endpoint.strip_prefix("tls://") {
            (true, r)
        } else if let Some(r) = self.endpoint.strip_prefix("tcp://") {
            (false, r)
        } else {
            return Err("endpoint must start with tcp:// or tls://".into());
        };
        let (host, port) = rest
            .rsplit_once(':')
            .ok_or("endpoint needs a port, as in tls://siem.lan:6514")?;
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(|| format!("{port:?} is not a port"))?;
        if host.is_empty() || host.contains(['/', '@', ' ']) {
            return Err(format!("{host:?} is not a host name or address"));
        }
        Ok((tls, host, port))
    }
}

/// Network settings for interfaces the config names. Others use DHCP.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Network {
    #[serde(default)]
    pub interfaces: Vec<Interface>,
}

/// One interface, matched by exactly one of `name` and `mac`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Interface {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// DHCP and IPv6 autoconfiguration. Defaults to on when there are no `addresses`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhcp: Option<bool>,
    /// Static addresses with their prefix length, such as `10.0.10.5/24`.
    #[serde(default)]
    pub addresses: Vec<String>,
    #[serde(default)]
    pub gateways: Vec<String>,
    #[serde(default)]
    pub dns: Vec<String>,
}

impl Interface {
    pub fn dhcp(&self) -> bool {
        self.dhcp.unwrap_or(self.addresses.is_empty())
    }
}

impl std::fmt::Display for Interface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.name, &self.mac) {
            (Some(n), _) => write!(f, "{n}"),
            (None, Some(m)) => write!(f, "mac {m}"),
            (None, None) => write!(f, "<unmatched interface>"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Identity {
    #[serde(default)]
    pub users: Vec<User>,
    #[serde(default)]
    pub groups: Vec<Group>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct User {
    pub name: String,
    pub uid: u32,
    #[serde(default)]
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Group {
    pub name: String,
    pub gid: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Storage {
    #[serde(default)]
    pub pools: Vec<Pool>,
    #[serde(default)]
    pub datasets: Vec<Dataset>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<Volume>,
    /// Disks whose existing signatures may be destroyed, named by serial.
    #[serde(default)]
    pub wipe: Vec<Wipe>,
    #[serde(default)]
    pub snapshot_policies: Vec<SnapshotPolicy>,
    #[serde(default, skip_serializing_if = "Replication::is_empty")]
    pub replication: Replication,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provisioning: Vec<Provisioner>,
}

/// Who may make and destroy volumes below one dataset, such as Kubernetes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Provisioner {
    /// The name in its certificate, whose role is `provision`.
    pub name: String,
    /// The dataset. What is right below it is the provisioner's, so nothing
    /// else in the config can be there.
    pub parent: String,
    /// The qualified names of the machines that may use its block devices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
}

/// Copies of datasets between hosts: the one that keeps them fetches them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Replication {
    /// Who may fetch from this host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<Reader>,
    /// What this host fetches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pull: Vec<Pull>,
}

impl Replication {
    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.pull.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Reader {
    /// The name in its certificate.
    pub name: String,
    /// These, without their children.
    pub datasets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Pull {
    pub name: String,
    /// The other host, as `nookctl -e` takes it.
    pub from: String,
    /// PEM certificate of the CA that signed the other host's certificate.
    pub ca: String,
    /// The certificate that the other host's CA signed for this host, in PEM.
    pub cert: String,
    /// On the other host: these, without their children.
    pub datasets: Vec<String>,
    /// The dataset on this host that the copies go below.
    pub into: String,
    pub keep: Keep,
}

impl Pull {
    /// Where the copy of `dataset` goes: its place in its pool, below `into`.
    pub fn copy_of(&self, dataset: &str) -> String {
        let path = dataset.split_once('/').map_or(dataset, |(_, path)| path);
        format!("{}/{path}", self.into)
    }
}

impl Storage {
    /// How many snapshots of each kind to keep, by dataset.
    pub fn snapshot_retention(&self) -> BTreeMap<String, Keep> {
        self.snapshot_policies
            .iter()
            .flat_map(|p| p.datasets.iter().map(|d| (d.clone(), p.keep)))
            .collect()
    }
}

/// Automatic snapshots of `datasets`, each taken once a period and pruned to `keep`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SnapshotPolicy {
    pub name: String,
    pub datasets: Vec<String>,
    pub keep: Keep,
}

/// Snapshots to keep of each kind. 0, the default, takes none of that kind and
/// leaves any already taken alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Keep {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub hourly: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub daily: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub weekly: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub monthly: u32,
}

impl Keep {
    pub fn kinds(&self) -> [(&'static str, u32); 4] {
        [
            ("hourly", self.hourly),
            ("daily", self.daily),
            ("weekly", self.weekly),
            ("monthly", self.monthly),
        ]
    }
}

impl std::fmt::Display for Keep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kept: Vec<String> = self
            .kinds()
            .iter()
            .filter(|(_, n)| *n > 0)
            .map(|(k, n)| format!("{n} {k}"))
            .collect();
        if kept.is_empty() {
            write!(f, "none")
        } else {
            write!(f, "{}", kept.join(", "))
        }
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PoolMode {
    Import,
    Create,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Layout {
    Stripe,
    Mirror,
    Raidz1,
    Raidz2,
    Raidz3,
}

impl Layout {
    pub fn min_disks(self) -> usize {
        match self {
            Layout::Stripe => 1,
            Layout::Mirror | Layout::Raidz1 => 2,
            Layout::Raidz2 => 3,
            Layout::Raidz3 => 4,
        }
    }

    /// The vdev type keyword for `zpool create`, or `None` for a plain stripe.
    pub fn vdev_keyword(self) -> Option<&'static str> {
        match self {
            Layout::Stripe => None,
            Layout::Mirror => Some("mirror"),
            Layout::Raidz1 => Some("raidz1"),
            Layout::Raidz2 => Some("raidz2"),
            Layout::Raidz3 => Some("raidz3"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Pool {
    pub name: String,
    pub mode: PoolMode,
    /// Pool GUID as a decimal string, as printed by `zpool get guid`. Required for import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<Layout>,
    #[serde(default)]
    pub disks: Vec<DiskRef>,
    /// Data vdevs beside the first. One the pool doesn't have yet is added to it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_vdevs: Vec<ExtraVdev>,
    #[serde(default)]
    pub spares: Vec<DiskRef>,
    /// Pool properties passed to `zpool create -o`.
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    #[serde(default)]
    pub read_only: bool,
}

impl Pool {
    pub fn guid_u64(&self) -> Option<u64> {
        self.guid.as_deref().and_then(|g| g.parse().ok())
    }

    /// Every disk the config names for data, in any vdev.
    pub fn data_disks(&self) -> impl Iterator<Item = &DiskRef> {
        self.disks
            .iter()
            .chain(self.extra_vdevs.iter().flat_map(|v| &v.disks))
    }
}

/// One whole data vdev, laid out like the pool's others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ExtraVdev {
    pub disks: Vec<DiskRef>,
}

/// A disk claimed by stable identity. Exactly one of the fields is set.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DiskRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wwn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
}

impl std::fmt::Display for DiskRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (&self.wwn, &self.serial) {
            (Some(w), _) => write!(f, "wwn {w}"),
            (None, Some(s)) => write!(f, "serial {s}"),
            (None, None) => write!(f, "<empty disk reference>"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Dataset {
    pub name: String,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
    /// Who owns the dataset's top directory. Only that directory changes;
    /// nothing inside it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    /// Permission bits in octal, such as "0775"; unset leaves them as they are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl Owner {
    /// `mode` as a number.
    pub fn mode_bits(&self) -> Option<u32> {
        self.mode
            .as_deref()
            .and_then(|m| u32::from_str_radix(m, 8).ok())
            .filter(|m| *m <= 0o7777)
    }
}

impl Dataset {
    pub fn pool(&self) -> &str {
        self.name.split('/').next().unwrap_or(&self.name)
    }
}

/// A block device on a pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Volume {
    pub name: String,
    /// Such as `100G`. It can grow later, but not shrink.
    pub size: String,
    /// Such as `16K`, the default. Only used when the volume is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_size: Option<String>,
    /// Take space from the pool only as it is written, instead of setting all of
    /// it aside.
    #[serde(default)]
    pub sparse: bool,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
}

impl Volume {
    /// What ZFS uses when asked for nothing else.
    pub const BLOCK: u64 = 16 << 10;

    pub fn pool(&self) -> &str {
        self.name.split('/').next().unwrap_or(&self.name)
    }

    pub fn bytes(&self) -> Result<u64, String> {
        props::parse_size(&self.size)
    }

    pub fn block_bytes(&self) -> Result<u64, String> {
        match &self.block_size {
            Some(b) => props::parse_size(b),
            None => Ok(Self::BLOCK),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Wipe {
    pub serial: String,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("parse config: {0}")]
    Parse(#[from] serde_yaml_ng::Error),
    #[error("invalid config:\n{}", format_errors(.0))]
    Invalid(Vec<ValidationError>),
}

fn format_errors(errs: &[ValidationError]) -> String {
    errs.iter()
        .map(|e| format!("  - {e}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Config {
    /// Parse YAML and validate it.
    pub fn from_yaml(s: &str) -> Result<Config, Error> {
        serde_yaml_ng::from_str::<Config>(s)?.validated()
    }

    /// The config, if it passes validation.
    pub fn validated(self) -> Result<Config, Error> {
        let errs = validate(&self);
        if errs.is_empty() {
            Ok(self)
        } else {
            Err(Error::Invalid(errs))
        }
    }

    pub fn to_yaml(&self) -> String {
        serde_yaml_ng::to_string(self).expect("config always serializes")
    }

    pub fn pool(&self, name: &str) -> Option<&Pool> {
        self.storage.pools.iter().find(|p| p.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
version: v1alpha1
host:
  hostname: tank-01
identity:
  groups: [{ name: media, gid: 2000 }]
  users: [{ name: media, uid: 2000, groups: [media] }]
storage:
  pools:
    - name: tank
      mode: import
      guid: "1234567890123456789"
      disks:
        - wwn: "0x5000c500a1b2c3d4"
      spares:
        - serial: ZCH0FFE1
  datasets:
    - name: tank/media
      properties: { recordsize: 1M, compression: zstd, quota: 20T }
    - name: tank/apps
"#;

    #[test]
    fn parses_example() {
        let cfg = Config::from_yaml(EXAMPLE).unwrap();
        assert_eq!(cfg.storage.pools[0].guid_u64(), Some(1234567890123456789));
        assert_eq!(cfg.storage.datasets[0].pool(), "tank");
        assert_eq!(cfg.host.hostname.as_deref(), Some("tank-01"));
    }

    #[test]
    fn round_trips() {
        let cfg = Config::from_yaml(EXAMPLE).unwrap();
        let again = Config::from_yaml(&cfg.to_yaml()).unwrap();
        assert_eq!(cfg, again);
    }

    #[test]
    fn rejects_unknown_fields() {
        let err = Config::from_yaml("version: v1alpha1\ncontainers: []\n").unwrap_err();
        assert!(matches!(err, Error::Parse(_)), "{err}");
    }

    #[test]
    fn reports_all_validation_errors() {
        let err = Config::from_yaml("version: v2\nhost: { hostname: 'bad_host' }\n").unwrap_err();
        let Error::Invalid(errs) = err else {
            panic!("expected validation error")
        };
        assert_eq!(errs.len(), 2, "{errs:?}");
    }
}
