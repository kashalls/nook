//! Containers the host runs, and what each may see and do.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::iscsi::ISCSI_PORT;
use crate::nvme::NVME_PORT;
use crate::props::parse_size;
use crate::validate::{Errs, valid_dataset_name, valid_label};
use crate::{Access, Config, Digest, Group, Reference, SignedBy};

/// A container that runs for as long as the host does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Workload {
    pub name: String,
    /// `REGISTRY/REPOSITORY` with a tag, a digest or both.
    pub image: String,
    /// Who must have signed the image: a key, as in `cosign.pub`, or the
    /// workflows of a repository on GitHub. An image without it doesn't run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_by: Option<SignedBy>,
    /// The user in `identity.users` that owns the workload's files in its
    /// datasets. The container sees them as its own user's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// For a service that acts as whoever logs in to it, such as a file
    /// server: the users in `identity.users` it may switch to. It sees them
    /// under their own names and IDs, and they own their files as on the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<String>,
    /// Run instead of the image's entrypoint, whose default arguments then
    /// don't apply either.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Given instead of the image's default arguments.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Added to the image's environment, replacing variables it also sets.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The most memory it may use, such as `2G`. One that needs more is
    /// stopped and started again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// The only host storage the workload can see.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bind: Vec<Binding>,
    #[serde(default)]
    pub network: WorkloadNetwork,
    /// Off, the container has only IPv4, and its ports don't answer on the
    /// host's IPv6 addresses.
    #[serde(default = "on", skip_serializing_if = "Clone::clone")]
    pub ipv6: bool,
    /// Ports of the host's that lead to the container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
    /// The host's devices it may use.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<Device>,
    /// For an SMB server: what it shares, in [`SHARES_FILE`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<Share>,
}

fn on() -> bool {
    true
}

/// A folder that an SMB server offers under a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Share {
    pub name: String,
    /// In the container: one of its bindings, or a folder below one.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Binding {
    pub dataset: String,
    /// Where the container sees it.
    pub path: String,
    #[serde(default)]
    pub access: Access,
    /// Snapshot the dataset each time the workload gets another image, while
    /// nothing in the workload writes to it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot_before_update: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Device {
    /// One of the names that stay the same: see [`device_kind`].
    pub device: String,
    /// Where the container sees it.
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceKind {
    /// A USB serial port, such as a Zigbee stick. One program uses it at a time.
    Serial,
    /// What renders and transcodes on a GPU, but not what drives its screens.
    Gpu,
}

impl DeviceKind {
    /// Whether the kernel names such a device `node`, as in `/dev/ttyUSB0`.
    pub fn has_node(self, node: &str) -> bool {
        let prefixes: &[&str] = match self {
            Self::Serial => &["/dev/ttyUSB", "/dev/ttyACM"],
            Self::Gpu => &["/dev/dri/renderD"],
        };
        prefixes.iter().any(|p| {
            node.strip_prefix(p)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    }
}

/// What the device called `path` is, if a workload may have it. Only names that
/// udev gives by hardware or port count: those like `/dev/ttyUSB0` can be
/// another device after the next boot.
pub fn device_kind(path: &str) -> Option<DeviceKind> {
    let name = |dir: &str| {
        path.strip_prefix(dir).filter(|n| {
            !matches!(*n, "" | "." | "..")
                && n.len() <= 255
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"#+-.:=@_".contains(&b))
        })
    };
    if name("/dev/serial/by-id/").is_some() || name("/dev/serial/by-path/").is_some() {
        return Some(DeviceKind::Serial);
    }
    name("/dev/dri/by-path/")?
        .ends_with("-render")
        .then_some(DeviceKind::Gpu)
}

/// What udev calls the GPU at a PCI address such as `0000:00:02.0`.
pub fn gpu_at(address: &str) -> String {
    format!("/dev/dri/by-path/pci-{address}-render")
}

/// The PCI address of the GPU that udev calls `path`.
pub fn gpu_address(path: &str) -> Option<&str> {
    let address = path
        .strip_prefix("/dev/dri/by-path/pci-")?
        .strip_suffix("-render")?;
    address
        .bytes()
        .all(|b| b.is_ascii_hexdigit() || b":.".contains(&b))
        .then_some(address)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkloadNetwork {
    /// A network of its own, reachable only on `ports`.
    #[default]
    Private,
    /// The host's, with every port the workload opens.
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Port {
    pub host: u16,
    pub container: u16,
    #[serde(default)]
    pub protocol: Protocol,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}

/// What a workload can be granted beyond its image, datasets and ports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Open ports below 1024 inside the container.
    NetBindService,
    /// Read the SMB password hashes of its `users`, in [`PASSWORD_FILE`].
    SmbPasswords,
}

/// Where a workload with [`Capability::SmbPasswords`] finds its users' password
/// hashes, in the format of Samba's `smbpasswd`. Replaced when one changes.
pub const PASSWORD_FILE: &str = "/run/nook/smbpasswd";
/// Where it finds its `shares`, as sections of Samba's `smb.conf`.
pub const SHARES_FILE: &str = "/run/nook/shares.conf";
const PASSWORD_DIR: &str = "/run/nook";

/// Users' passwords for SMB, by user name.
pub type Passwords = BTreeMap<String, Password>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Password {
    /// In hex. Enough to log in over SMB with, so as secret as the password.
    pub nt_hash: String,
    /// Unix seconds.
    pub set_at: u64,
}

/// Workloads' containers run as host IDs from here up, so nobody else may have
/// them: 65536 for each workload.
pub const ID_BASE: u32 = 1 << 30;

/// A workload as it was approved: what its units work from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Deployment {
    pub workload: Workload,
    /// What the image's name stood for when it was planned.
    pub digest: Digest,
    /// The host's ID for the container's root.
    pub id_base: u32,
    /// `workload.user`, looked up in `identity`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<FileOwner>,
    /// `workload.users`, looked up in `identity`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<Account>,
}

/// A user of the host's that a workload may act as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Account {
    pub name: String,
    pub uid: u32,
    /// Never empty; the first owns new files.
    pub groups: Vec<Group>,
}

impl Workload {
    pub fn reads_passwords(&self) -> bool {
        self.capabilities.contains(&Capability::SmbPasswords)
    }

    /// `memory` in bytes.
    pub fn memory_limit(&self) -> Option<u64> {
        parse_size(self.memory.as_ref()?).ok()
    }

    /// The binding that a path in the container is in.
    pub fn binding_at(&self, path: &str) -> Option<&Binding> {
        self.bind.iter().find(|b| within(path, &b.path))
    }

    /// Its `users` and their groups.
    pub fn accounts(&self, cfg: &Config) -> Vec<Account> {
        let group = |name: &String| cfg.identity.groups.iter().find(|g| g.name == *name);
        self.users
            .iter()
            .filter_map(|name| cfg.identity.users.iter().find(|u| u.name == *name))
            .map(|u| Account {
                name: u.name.clone(),
                uid: u.uid,
                groups: u.groups.iter().filter_map(group).cloned().collect(),
            })
            .collect()
    }

    /// Its `user` and that user's groups, the first of which owns new files.
    pub fn owner(&self, cfg: &Config) -> Option<FileOwner> {
        let user = self.user.as_ref()?;
        let user = cfg.identity.users.iter().find(|u| u.name == *user)?;
        let groups: Vec<u32> = user
            .groups
            .iter()
            .filter_map(|g| cfg.identity.groups.iter().find(|x| x.name == *g))
            .map(|g| g.gid)
            .collect();
        Some(FileOwner {
            uid: user.uid,
            gid: *groups.first()?,
            groups,
        })
    }
}

impl Deployment {
    /// The datasets to snapshot before this replaces `from`.
    pub fn snapshots_after(&self, from: &Self) -> Vec<&str> {
        self.workload
            .bind
            .iter()
            .filter(|b| b.snapshot_before_update && self.digest != from.digest)
            .map(|b| b.dataset.as_str())
            .collect()
    }

    /// What the steps that get its image work from, which see nothing else.
    pub fn wanted(&self) -> WantedImage {
        WantedImage {
            image: self.workload.image.clone(),
            digest: self.digest.clone(),
            signed_by: self.workload.signed_by.clone(),
            mounts: self
                .workload
                .bind
                .iter()
                .map(|b| b.path.clone())
                .chain(self.workload.reads_passwords().then(|| PASSWORD_DIR.into()))
                .collect(),
        }
    }
}

/// What a workload ran before its last update, to go back to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Previous {
    pub image: String,
    pub digest: Digest,
    /// Of its datasets, as `dataset@name`, taken just before the update.
    pub snapshots: Vec<String>,
}

/// What follows a workload's name in the steps that get its next image while it
/// still runs. No workload's name has a dot.
pub const NEXT: &str = ".next";

/// The image to run, and where it needs folders to mount datasets on: it is
/// read-only, so they have to be packed with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WantedImage {
    pub image: String,
    pub digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_by: Option<SignedBy>,
    pub mounts: Vec<String>,
}

/// Whose files a workload reads and writes in its datasets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FileOwner {
    pub uid: u32,
    pub gid: u32,
    #[serde(default)]
    pub groups: Vec<u32>,
}

/// Less than this and the runtime itself may not start.
const MIN_MEMORY: u64 = 16 << 20;

/// Filled in by Nook in every container.
const OWN_PATHS: &[&str] = &["/dev", "/proc", "/sys", "/tmp"];

/// What every container has in `/dev`.
const OWN_DEVICES: &[&str] = &[
    "console", "core", "fd", "full", "mqueue", "null", "ptmx", "pts", "random", "shm", "stderr",
    "stdin", "stdout", "tty", "urandom", "zero",
];

/// Whether `path` is `dir` or below it.
fn within(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn valid_path(p: &str) -> bool {
    p.len() <= 1024
        && !p.contains(|c: char| c.is_control())
        && p.strip_prefix('/')
            .is_some_and(|rest| rest.split('/').all(|c| !matches!(c, "" | "." | "..")))
}

/// Ports the host answers on itself.
fn host_ports(cfg: &Config) -> BTreeMap<(Protocol, u16), String> {
    let mut ports = BTreeMap::from([
        ((Protocol::Tcp, 51000), "Nook's API".to_string()),
        ((Protocol::Tcp, 9273), "Nook's metrics".to_string()),
    ]);
    if !cfg.shares.nfs.is_empty() {
        for protocol in [Protocol::Tcp, Protocol::Udp] {
            for port in [111, 2049] {
                ports.insert((protocol, port), "NFS".into());
            }
        }
    }
    let provisioned = cfg.storage.provisioning.iter().any(|p| !p.hosts.is_empty());
    if !cfg.shares.nvme.is_empty() || provisioned {
        ports.insert((Protocol::Tcp, NVME_PORT), "NVMe".into());
    }
    if !cfg.shares.iscsi.is_empty() {
        ports.insert((Protocol::Tcp, ISCSI_PORT), "iSCSI".into());
    }
    ports
}

pub(crate) fn validate(cfg: &Config, e: &mut Errs) {
    let mut names = BTreeSet::new();
    let mut ports = host_ports(cfg);
    for (i, w) in cfg.workloads.iter().enumerate() {
        let p = format!("workloads[{i}]");
        if !valid_label(&w.name) {
            e.push(
                format!("{p}.name"),
                format!(
                    "{:?} must be lowercase letters, digits and hyphens, at most 63",
                    w.name
                ),
            );
        }
        if !names.insert(w.name.as_str()) {
            e.push(&p, format!("duplicate workload name {:?}", w.name));
        }
        if let Err(err) = w.image.parse::<Reference>() {
            e.push(format!("{p}.image"), err.to_string());
        }
        match &w.user {
            Some(u) => match cfg.identity.users.iter().find(|x| x.name == *u) {
                None => e.push(
                    format!("{p}.user"),
                    format!("user {u:?} is not defined in identity.users"),
                ),
                Some(x) if x.groups.is_empty() => e.push(
                    format!("{p}.user"),
                    format!("user {u:?} needs a group: its first owns the workload's files"),
                ),
                Some(_) => {}
            },
            None if !w.bind.is_empty() && w.users.is_empty() => e.push(
                format!("{p}.user"),
                "needed to own the workload's files in the datasets it binds",
            ),
            _ => {}
        }
        validate_users(cfg, w, &p, e);
        for (field, list) in [("command", &w.command), ("args", &w.args)] {
            if list.iter().any(|a| a.contains('\0')) {
                e.push(format!("{p}.{field}"), "can't contain a NUL character");
            }
        }
        if w.command.first().is_some_and(String::is_empty) {
            e.push(format!("{p}.command"), "doesn't name a program");
        }
        for (k, v) in &w.env {
            if k.is_empty() || k.contains(['=', '\0']) || v.contains('\0') {
                e.push(format!("{p}.env"), format!("invalid variable {k:?}"));
            }
        }
        match w.memory.as_deref().map(parse_size) {
            Some(Err(err)) => e.push(format!("{p}.memory"), err),
            Some(Ok(n)) if n < MIN_MEMORY => {
                e.push(format!("{p}.memory"), "must be at least 16M");
            }
            _ => {}
        }
        validate_bindings(cfg, w, &p, e);
        validate_devices(cfg, i, &p, e);
        validate_shares(w, &p, e);
        if w.network == WorkloadNetwork::Host && !w.ports.is_empty() {
            e.push(
                format!("{p}.ports"),
                "with network: host the workload's ports are already the host's",
            );
        }
        if w.network == WorkloadNetwork::Host && !w.ipv6 {
            e.push(
                format!("{p}.ipv6"),
                "can't be turned off with network: host, where the workload has the host's addresses",
            );
        }
        if w.network == WorkloadNetwork::Host
            && w.capabilities.contains(&Capability::NetBindService)
        {
            e.push(
                format!("{p}.capabilities"),
                "net_bind_service doesn't work with network: host, where ports below 1024 are for the host",
            );
        }
        for (j, port) in w.ports.iter().enumerate() {
            let pp = format!("{p}.ports[{j}]");
            if port.host == 0 || port.container == 0 {
                e.push(&pp, "0 is not a port");
            } else if let Some(by) = ports.insert((port.protocol, port.host), pp.clone()) {
                e.push(
                    &pp,
                    format!("host port {} is already used by {by}", port.host),
                );
            }
        }
    }
}

fn validate_users(cfg: &Config, w: &Workload, p: &str, e: &mut Errs) {
    if w.user.is_some() && !w.users.is_empty() {
        e.push(
            format!("{p}.users"),
            "a workload has either a user or users, not both",
        );
    }
    if w.reads_passwords() {
        if w.users.is_empty() {
            e.push(
                format!("{p}.capabilities"),
                "smb_passwords are those of the workload's users, and it lists none",
            );
        }
        for (j, b) in w.bind.iter().enumerate() {
            if within(PASSWORD_DIR, &b.path) || within(&b.path, PASSWORD_DIR) {
                e.push(
                    format!("{p}.bind[{j}].path"),
                    format!("with smb_passwords, Nook provides {PASSWORD_DIR}"),
                );
            }
        }
    }
    for (j, name) in w.users.iter().enumerate() {
        let up = format!("{p}.users[{j}]");
        if w.users[..j].contains(name) {
            e.push(&up, format!("duplicate user {name:?}"));
            continue;
        }
        let Some(user) = cfg.identity.users.iter().find(|u| u.name == *name) else {
            e.push(
                &up,
                format!("user {name:?} is not defined in identity.users"),
            );
            continue;
        };
        if user.groups.is_empty() {
            e.push(
                &up,
                format!("user {name:?} needs a group: its first owns the files it makes"),
            );
        }
        let gids = cfg
            .identity
            .groups
            .iter()
            .filter(|g| user.groups.contains(&g.name));
        for id in gids.map(|g| g.gid).chain([user.uid]) {
            if id > u32::from(u16::MAX) {
                e.push(
                    &up,
                    format!("has ID {id}, but containers only have IDs up to 65535"),
                );
            }
        }
    }
}

fn validate_bindings(cfg: &Config, w: &Workload, p: &str, e: &mut Errs) {
    for (j, b) in w.bind.iter().enumerate() {
        let bp = format!("{p}.bind[{j}]");
        if let Err(msg) = valid_dataset_name(&b.dataset) {
            e.push(format!("{bp}.dataset"), msg);
        } else {
            let name = b.dataset.split('/').next().unwrap_or_default();
            match cfg.storage.pools.iter().find(|pool| pool.name == name) {
                None => e.push(
                    format!("{bp}.dataset"),
                    format!("{:?} is not on a pool in storage.pools", b.dataset),
                ),
                Some(pool) if pool.read_only && b.access == Access::Rw => e.push(
                    format!("{bp}.access"),
                    format!("pool {name} is imported read-only"),
                ),
                Some(_) => {}
            }
        }
        if b.snapshot_before_update && b.access == Access::Ro {
            e.push(
                format!("{bp}.snapshotBeforeUpdate"),
                "the workload can't change a dataset it only reads",
            );
        }
        if !valid_path(&b.path) {
            e.push(
                format!("{bp}.path"),
                format!("{:?} is not an absolute path without . or ..", b.path),
            );
        } else if let Some(own) = OWN_PATHS.iter().find(|own| within(&b.path, own)) {
            e.push(
                format!("{bp}.path"),
                format!("Nook provides {own} in every container"),
            );
        }
        // A dataset can't be mounted inside another without a folder for it
        // there, which would mean writing to that dataset.
        if let Some(other) = w.bind[..j]
            .iter()
            .find(|o| within(&b.path, &o.path) || within(&o.path, &b.path))
        {
            e.push(
                format!("{bp}.path"),
                format!("overlaps the binding at {}", other.path),
            );
        }
    }
}

fn validate_devices(cfg: &Config, i: usize, p: &str, e: &mut Errs) {
    let devices = &cfg.workloads[i].devices;
    for (j, d) in devices.iter().enumerate() {
        let dp = format!("{p}.devices[{j}]");
        match device_kind(&d.device) {
            None => e.push(
                format!("{dp}.device"),
                format!(
                    "{:?} is not one of those that `nookctl devices` lists",
                    d.device
                ),
            ),
            Some(DeviceKind::Serial) => {
                let user = cfg.workloads[..i]
                    .iter()
                    .find(|w| w.devices.iter().any(|o| o.device == d.device));
                if let Some(w) = user {
                    e.push(
                        format!("{dp}.device"),
                        format!("workload {} already uses it", w.name),
                    );
                }
            }
            Some(DeviceKind::Gpu) => {}
        }
        let name = d.path.strip_prefix("/dev/").filter(|_| valid_path(&d.path));
        match name.map(|n| n.split('/').next().unwrap_or_default()) {
            None => e.push(
                format!("{dp}.path"),
                format!("{:?} is not a path in /dev", d.path),
            ),
            Some(own) if OWN_DEVICES.contains(&own) => e.push(
                format!("{dp}.path"),
                format!("Nook provides /dev/{own} in every container"),
            ),
            Some(_) => {}
        }
        if devices[..j]
            .iter()
            .any(|o| within(&d.path, &o.path) || within(&o.path, &d.path))
        {
            e.push(
                format!("{dp}.path"),
                format!("overlaps another device at {}", d.path),
            );
        }
    }
}

/// Names that mean something else to Samba.
const NOT_SHARES: &[&str] = &["global", "homes", "printers"];

fn validate_shares(w: &Workload, p: &str, e: &mut Errs) {
    if !w.shares.is_empty() && !w.reads_passwords() {
        e.push(
            format!("{p}.shares"),
            "nobody can log in to them without capabilities: [smb_passwords]",
        );
    }
    for (j, s) in w.shares.iter().enumerate() {
        let sp = format!("{p}.shares[{j}]");
        let name = s.name.to_lowercase();
        if name.is_empty()
            || s.name.chars().count() > 80
            || s.name.trim() != s.name
            || !s
                .name
                .chars()
                .all(|c| c.is_alphanumeric() || " -_.".contains(c))
            || NOT_SHARES.contains(&&name[..])
        {
            e.push(
                format!("{sp}.name"),
                format!(
                    "{:?} must be letters, digits, spaces and -_. , at most 80, and not {}",
                    s.name,
                    NOT_SHARES.join(", ")
                ),
            );
        }
        if w.shares[..j].iter().any(|o| o.name.to_lowercase() == name) {
            e.push(
                format!("{sp}.name"),
                format!("duplicate share {:?}", s.name),
            );
        }
        if !valid_path(&s.path) || w.binding_at(&s.path).is_none() {
            e.push(
                format!("{sp}.path"),
                format!("{:?} is not in any of the workload's bindings", s.path),
            );
        } else if s.path.contains(['%', '\\', '"']) || s.path.trim() != s.path {
            e.push(
                format!("{sp}.path"),
                format!(
                    "Samba can't share {:?}: no %, \\, \" or space at the end",
                    s.path
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(workloads: &str) -> Config {
        serde_yaml_ng::from_str(&format!(
            r#"
version: v1alpha1
identity:
  groups: [ {{ name: media, gid: 2000 }}, {{ name: apps, gid: 2100 }} ]
  users: [ {{ name: media, uid: 2000, groups: [media, apps] }}, {{ name: alone, uid: 2001 }} ]
storage:
  pools:
    - {{ name: tank, mode: import, guid: "42" }}
    - {{ name: old, mode: import, guid: "43", readOnly: true }}
shares: {{ nfs: [ {{ dataset: tank/media, clients: [ {{ hosts: "*" }} ] }} ] }}
workloads:
{workloads}"#
        ))
        .unwrap()
    }

    fn errors(workloads: &str) -> Vec<String> {
        crate::validate(&config(workloads))
            .iter()
            .map(ToString::to_string)
            .collect()
    }

    #[test]
    fn only_devices_with_names_that_stay_can_be_given() {
        for (path, kind) in [
            (
                "/dev/serial/by-id/usb-Stick_0x1-if00-port0",
                Some(DeviceKind::Serial),
            ),
            (
                "/dev/serial/by-path/pci-0000:00:14.0-usb-0:1:1.0",
                Some(DeviceKind::Serial),
            ),
            (
                "/dev/dri/by-path/pci-0000:00:02.0-render",
                Some(DeviceKind::Gpu),
            ),
            ("/dev/dri/by-path/pci-0000:00:02.0-card", None),
            ("/dev/dri/renderD128", None),
            ("/dev/ttyUSB0", None),
            ("/dev/serial/by-id/", None),
            ("/dev/serial/by-id/..", None),
            ("/dev/serial/by-id/../../sda", None),
            ("/dev/disk/by-id/ata-x", None),
            ("/dev/mem", None),
        ] {
            assert_eq!(device_kind(path), kind, "{path}");
        }
        assert_eq!(gpu_address(&gpu_at("0000:00:02.0")), Some("0000:00:02.0"));
        assert_eq!(gpu_address("/dev/dri/by-path/pci-x y-render"), None);
        assert!(DeviceKind::Serial.has_node("/dev/ttyUSB12"));
        assert!(DeviceKind::Gpu.has_node("/dev/dri/renderD128"));
        for node in ["/dev/sda", "/dev/ttyS0", "/dev/ttyUSB", "/dev/ttyUSB0/x"] {
            assert!(!DeviceKind::Serial.has_node(node), "{node}");
        }
    }

    #[test]
    fn devices_are_checked() {
        let w = |name: &str, devices: &str| {
            format!("  - {{ name: {name}, image: docker.io/a/b:1, devices: [ {devices} ] }}\n")
        };
        let stick = "{ device: /dev/serial/by-id/usb-a, path: /dev/ttyUSB0 }";
        let gpu =
            "{ device: \"/dev/dri/by-path/pci-0000:00:02.0-render\", path: /dev/dri/renderD128 }";
        assert!(errors(&(w("a", &format!("{stick}, {gpu}")) + &w("b", gpu))).is_empty());
        for (devices, error) in [
            ("{ device: /dev/sda, path: /dev/sda }", "nookctl devices"),
            (
                "{ device: /dev/serial/by-id/usb-b, path: /ttyUSB0 }",
                "not a path in /dev",
            ),
            (
                "{ device: /dev/serial/by-id/usb-b, path: /dev/../x }",
                "not a path in /dev",
            ),
            (
                "{ device: /dev/serial/by-id/usb-b, path: /dev/null }",
                "provides /dev/null",
            ),
            (
                "{ device: /dev/serial/by-id/usb-b, path: /dev/pts/0 }",
                "provides /dev/pts",
            ),
            (&format!("{stick}, {stick}")[..], "overlaps"),
        ] {
            let found = errors(&w("a", devices));
            assert!(
                found.iter().any(|e| e.contains(error)),
                "{devices}: {found:?}"
            );
        }
        let twice = errors(&(w("a", stick) + &w("b", stick)));
        assert_eq!(twice.len(), 1, "{twice:?}");
        assert!(twice[0].contains("workload a already uses it"), "{twice:?}");
    }

    #[test]
    fn a_workload_gets_little_unless_it_asks() {
        let yaml = r#"
  - name: jellyfin
    image: docker.io/jellyfin/jellyfin:10.11
    user: media
    env: { TZ: UTC }
    bind:
      - { dataset: tank/apps/jellyfin, path: /config, access: rw }
      - { dataset: tank/media, path: /media }
      - { dataset: old, path: /media-old }
    ports: [ { host: 8096, container: 8096 }, { host: 8096, container: 1, protocol: udp } ]
    ipv6: false
  - name: plain
    image: ghcr.io/a/b:1
"#;
        assert_eq!(errors(yaml), Vec::<String>::new());
        let cfg = config(yaml);
        assert_eq!(cfg.workloads[0].bind[1].access, Access::Ro);
        let plain = &cfg.workloads[1];
        assert_eq!(plain.network, WorkloadNetwork::Private);
        assert!(plain.ipv6 && !cfg.workloads[0].ipv6);
        assert_eq!(plain.signed_by, None);
        assert!(plain.capabilities.is_empty() && plain.ports.is_empty());
        assert_eq!(plain.owner(&cfg), None);
        let owner = cfg.workloads[0].owner(&cfg).unwrap();
        assert_eq!(
            (owner.uid, owner.gid, owner.groups),
            (2000, 2000, vec![2000, 2100])
        );
    }

    #[test]
    fn unclear_workloads_are_refused() {
        let e = errors(
            r#"
  - { name: ../up, image: "alpine:3", user: nobody, env: { "A=B": x } }
  - { name: a, image: "ghcr.io/a/b:1", network: host, ipv6: false, capabilities: [net_bind_service], command: [""], args: ["a\0"], ports: [ { host: 80, container: 80 } ] }
  - { name: a, image: "ghcr.io/a/b:1", bind: [ { dataset: tank/a, path: /a } ] }
  - name: b
    image: ghcr.io/a/b:1
    ports: [ { host: 80, container: 1 }, { host: 51000, container: 1 }, { host: 2049, container: 1 }, { host: 0, container: 1 } ]
  - name: c
    image: ghcr.io/a/b:1
    user: media
    bind:
      - { dataset: other/x, path: /x }
      - { dataset: old/x, path: /old, access: rw }
      - { dataset: tank/x, path: /data/../etc }
      - { dataset: tank/x, path: /proc/1 }
      - { dataset: tank/x, path: / }
      - { dataset: tank/x, path: /x/y }
      - { dataset: tank/x, path: /tmpfiles, snapshotBeforeUpdate: true }
  - { name: d, image: "ghcr.io/a/b:1", user: alone, memory: lots }
  - { name: e, image: "ghcr.io/a/b:1", memory: "512" }
  - { name: f, image: "ghcr.io/a/b:1", memory: 1.5G }
"#,
        );
        assert!(!e.iter().any(|m| m.contains("workloads[7]")), "{e:#?}");
        for needle in [
            "workloads[5].memory: \"lots\" is not a size",
            "workloads[6].memory: must be at least 16M",
            "workloads[0].name",
            "workloads[0].image: \"alpine:3\" is not an image reference",
            "workloads[0].user: user \"nobody\"",
            "workloads[0].env",
            "workloads[1].args: can't contain a NUL",
            "workloads[1].command: doesn't name a program",
            "workloads[1].ports: with network: host",
            "workloads[1].ipv6: can't be turned off with network: host",
            "workloads[1].capabilities: net_bind_service doesn't work",
            "workloads[2]: duplicate workload name",
            "workloads[2].user: needed to own",
            "workloads[3].ports[0]: host port 80 is already used by workloads[1].ports[0]",
            "workloads[3].ports[1]: host port 51000 is already used by Nook's API",
            "workloads[3].ports[2]: host port 2049 is already used by NFS",
            "workloads[3].ports[3]: 0 is not a port",
            "workloads[4].bind[0].dataset",
            "workloads[4].bind[1].access: pool old is imported read-only",
            "workloads[4].bind[2].path",
            "workloads[4].bind[3].path: Nook provides /proc",
            "workloads[4].bind[4].path",
            "workloads[4].bind[5].path: overlaps the binding at /x",
            "workloads[5].user: user \"alone\" needs a group",
        ] {
            assert!(e.iter().any(|m| m.contains(needle)), "{needle}: {e:#?}");
        }
        let other: Vec<_> = e.iter().filter(|m| m.contains("bind[6]")).collect();
        assert!(
            other.len() == 1 && other[0].contains("snapshotBeforeUpdate: the workload can't"),
            "{e:#?}"
        );
    }

    #[test]
    fn a_workload_can_act_as_several_users() {
        let yaml = r#"
  - { name: files, image: "ghcr.io/a/b:1", users: [media], bind: [ { dataset: tank/a, path: /a } ] }
"#;
        assert_eq!(errors(yaml), Vec::<String>::new());
        let cfg = config(yaml);
        let w = &cfg.workloads[0];
        assert_eq!(w.owner(&cfg), None);
        let accounts = w.accounts(&cfg);
        let groups: Vec<_> = accounts[0]
            .groups
            .iter()
            .map(|g| (&g.name[..], g.gid))
            .collect();
        assert_eq!((accounts.len(), accounts[0].uid), (1, 2000));
        assert_eq!(groups, [("media", 2000), ("apps", 2100)]);

        let mut cfg = config(
            r#"  - { name: a, image: "ghcr.io/a/b:1", user: media, users: [alone, nope, media, media] }"#,
        );
        cfg.identity.groups[1].gid = 70000;
        let e: Vec<_> = crate::validate(&cfg)
            .iter()
            .map(ToString::to_string)
            .collect();
        for needle in [
            "workloads[0].users: a workload has either",
            "workloads[0].users[0]: user \"alone\" needs a group",
            "workloads[0].users[1]: user \"nope\" is not defined",
            "workloads[0].users[2]: has ID 70000",
            "workloads[0].users[3]: duplicate user",
        ] {
            assert!(e.iter().any(|m| m.contains(needle)), "{needle}: {e:#?}");
        }
    }

    #[test]
    fn passwords_need_users_and_their_own_folder() {
        let e = errors(
            r#"
  - { name: a, image: "ghcr.io/a/b:1", capabilities: [smb_passwords] }
  - name: b
    image: ghcr.io/a/b:1
    users: [media]
    capabilities: [smb_passwords]
    bind: [ { dataset: tank/a, path: /run }, { dataset: tank/b, path: /srv } ]
"#,
        );
        assert_eq!(e.len(), 2, "{e:#?}");
        assert!(e[0].starts_with("workloads[0].capabilities: smb_passwords"));
        assert!(e[1].starts_with("workloads[1].bind[0].path: with smb_passwords"));
    }

    #[test]
    fn shares_are_folders_it_has() {
        let yaml = r#"
  - name: files
    image: ghcr.io/a/b:1
    users: [media]
    capabilities: [smb_passwords]
    bind: [ { dataset: tank/a, path: /shares/a, access: rw }, { dataset: tank/b, path: /shares/b } ]
    shares: [ { name: Photos 2026, path: /shares/a }, { name: b, path: /shares/b/sub } ]
"#;
        assert_eq!(errors(yaml), Vec::<String>::new());
        let w = &config(yaml).workloads[0];
        let access: Vec<_> = w
            .shares
            .iter()
            .map(|s| w.binding_at(&s.path).unwrap().access)
            .collect();
        assert_eq!(access, [Access::Rw, Access::Ro]);

        let e = errors(
            r#"
  - name: a
    image: ghcr.io/a/b:1
    users: [media]
    bind: [ { dataset: tank/a, path: /shares } ]
    shares:
      - { name: Global, path: /shares }
      - { name: "a]\n[b", path: /shares }
      - { name: Media, path: /etc }
      - { name: media, path: /shares/../etc }
      - { name: c, path: "/shares/%U" }
      - { name: d, path: /sharesd }
      - { name: "", path: /shares }
"#,
        );
        for needle in [
            "workloads[0].shares: nobody can log in",
            "workloads[0].shares[0].name",
            "workloads[0].shares[1].name",
            "workloads[0].shares[2].path",
            "workloads[0].shares[3].name: duplicate share \"media\"",
            "workloads[0].shares[3].path",
            "workloads[0].shares[4].path: Samba can't share",
            "workloads[0].shares[5].path",
            "workloads[0].shares[6].name",
        ] {
            assert!(e.iter().any(|m| m.contains(needle)), "{needle}: {e:#?}");
        }
        assert_eq!(e.len(), 9, "{e:#?}");
    }

    #[test]
    fn there_is_no_privileged_mode() {
        for extra in ["privileged: true", "capabilities: [sys_admin]"] {
            let yaml = format!(
                "version: v1alpha1\nworkloads: [ {{ name: a, image: \"ghcr.io/a/b:1\", {extra} }} ]"
            );
            assert!(Config::from_yaml(&yaml).is_err(), "{extra}");
        }
    }
}
