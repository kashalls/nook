//! Turns a config and the observed state of a host into an ordered plan, and
//! applies a plan only when it is unblocked and, if destructive, approved.
//!
//! Safety rules enforced here:
//! - only disks named in the config are ever touched, matched by WWN or serial;
//! - a disk with any existing signature is wiped only if `storage.wipe` names its serial;
//! - pools are imported by GUID, never upgraded, and by force only as an approved takeover;
//! - datasets are never destroyed; unmanaged ones are reported;
//! - a pool only grows by whole vdevs like those it has, listed in `extraVdevs`;
//! - destructive steps need the plan's hash as approval, so a stale plan can't be applied;
//! - only Nook's own networkd files are written or removed.

mod apply;
mod observe;
mod planner;
mod rollback;
mod system;
pub mod time;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use nook_config::{
    Deployment, IscsiTarget, Keep, LogDestination, NfsExport, NvmeTarget, Owner, Provisioner,
    Replication,
};
use nook_disks::Signature;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use apply::{ApplyError, apply};
pub use observe::{ObserveError, Observed, ObservedDisk, mounted_at, observe};
pub use planner::plan;
pub use rollback::plan_rollback;
pub use system::{FakeSystem, LocalSystem, System};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum Step {
    #[serde(rename_all = "camelCase")]
    WipeDisk {
        disk: String,
        serial: String,
        device: PathBuf,
        signatures: Vec<Signature>,
    },
    #[serde(rename_all = "camelCase")]
    CreatePool {
        pool: String,
        vdev_type: Option<String>,
        devices: Vec<PathBuf>,
        /// Kernel names of `devices`, re-checked before the pool is created.
        disks: Vec<String>,
        spares: Vec<PathBuf>,
        spare_disks: Vec<String>,
        properties: BTreeMap<String, String>,
        /// Properties of the pool's root dataset.
        root_properties: BTreeMap<String, String>,
    },
    #[serde(rename_all = "camelCase")]
    ImportPool {
        pool: String,
        guid: u64,
        read_only: bool,
    },
    /// Import a pool that another system used last and didn't export.
    #[serde(rename_all = "camelCase")]
    TakeOverPool {
        pool: String,
        guid: u64,
        read_only: bool,
    },
    #[serde(rename_all = "camelCase")]
    AddSpare {
        pool: String,
        device: PathBuf,
        disk: String,
    },
    /// Add a data vdev to a pool, for good.
    #[serde(rename_all = "camelCase")]
    AddVdev {
        pool: String,
        vdev_type: Option<String>,
        devices: Vec<PathBuf>,
        /// Kernel names of `devices`.
        disks: Vec<String>,
        /// How many data vdevs the pool has afterwards.
        vdevs: usize,
    },
    /// Make a mirror or raidz vdev one disk wider.
    #[serde(rename_all = "camelCase")]
    AttachDisk {
        pool: String,
        vdev: String,
        device: PathBuf,
        disk: String,
        /// How many disks the vdev has afterwards.
        width: usize,
    },
    #[serde(rename_all = "camelCase")]
    ReplaceDisk {
        pool: String,
        /// The pool's name for the device being replaced: a path, or a GUID if
        /// the device is missing.
        old: String,
        /// Kernel name of the disk being replaced, if it is still attached.
        old_disk: Option<String>,
        device: PathBuf,
        disk: String,
    },
    #[serde(rename_all = "camelCase")]
    CreateDataset {
        dataset: String,
        properties: BTreeMap<String, String>,
    },
    #[serde(rename_all = "camelCase")]
    CreateVolume {
        volume: String,
        size: u64,
        sparse: bool,
        properties: BTreeMap<String, String>,
    },
    /// Only ever to a larger size.
    #[serde(rename_all = "camelCase")]
    GrowVolume {
        volume: String,
        from: u64,
        to: u64,
    },
    #[serde(rename_all = "camelCase")]
    SetProperty {
        dataset: String,
        property: String,
        from: Option<String>,
        to: String,
    },
    /// Change who owns a dataset's top directory.
    #[serde(rename_all = "camelCase")]
    SetOwner {
        dataset: String,
        /// Owner, group and permission bits as found; none if not yet created.
        from: Option<(u32, u32, u32)>,
        to: Owner,
    },
    #[serde(rename_all = "camelCase")]
    SetHostname {
        from: Option<String>,
        to: String,
    },
    #[serde(rename_all = "camelCase")]
    WriteNetworkFile {
        file: String,
        interface: String,
        /// The settings in short, for showing the plan.
        summary: String,
        content: String,
    },
    #[serde(rename_all = "camelCase")]
    RemoveNetworkFile {
        file: String,
    },
    RestartNetwork,
    #[serde(rename_all = "camelCase")]
    SetSnapshotRetention {
        from: BTreeMap<String, Keep>,
        to: BTreeMap<String, Keep>,
    },
    #[serde(rename_all = "camelCase")]
    SetReplication {
        from: Replication,
        to: Replication,
    },
    #[serde(rename_all = "camelCase")]
    SetProvisioning {
        from: Vec<Provisioner>,
        to: Vec<Provisioner>,
    },
    #[serde(rename_all = "camelCase")]
    SetLogDestinations {
        from: Vec<LogDestination>,
        to: Vec<LogDestination>,
    },
    #[serde(rename_all = "camelCase")]
    SetNfsExports {
        from: Vec<NfsExport>,
        to: Vec<NfsExport>,
    },
    #[serde(rename_all = "camelCase")]
    SetNvmeShares {
        from: Vec<NvmeTarget>,
        to: Vec<NvmeTarget>,
    },
    #[serde(rename_all = "camelCase")]
    SetIscsiShares {
        from: Vec<IscsiTarget>,
        to: Vec<IscsiTarget>,
    },
    /// Start a workload, or restart it with what changed.
    #[serde(rename_all = "camelCase")]
    DeployWorkload {
        from: Option<Box<Deployment>>,
        to: Box<Deployment>,
    },
    /// Go back to the image a workload ran before its last update, with the data
    /// its datasets had then.
    #[serde(rename_all = "camelCase")]
    RollBackWorkload {
        from: Box<Deployment>,
        to: Box<Deployment>,
        restore: Vec<Restore>,
    },
    /// Stop a workload and forget its image. Its datasets stay.
    #[serde(rename_all = "camelCase")]
    RemoveWorkload {
        name: String,
    },
}

/// A dataset to put back to a snapshot of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Restore {
    pub snapshot: String,
    /// The dataset's later snapshots. ZFS can't go back past one that exists.
    pub destroys: Vec<String>,
    /// The GUIDs of `snapshot` and then of `destroys`, so that another one
    /// under the same name isn't taken for one that was approved.
    pub guids: Vec<u64>,
}

impl Step {
    /// Whether the step waits for an image to download before it changes
    /// anything: an update leaves the old one running until then.
    pub fn downloads_first(&self) -> bool {
        match self {
            Step::DeployWorkload {
                from: Some(from),
                to,
            }
            | Step::RollBackWorkload { from, to, .. } => from.wanted() != to.wanted(),
            _ => false,
        }
    }

    /// Steps that write to disks which may hold data, taking over a pool, which
    /// another system may be writing to, adding a vdev or a disk, which can't be undone,
    /// going back to older data, and keeping fewer snapshots, which destroys the
    /// oldest. Property changes are never destructive because properties that can
    /// discard data are not accepted.
    pub fn destructive(&self) -> bool {
        match self {
            Step::WipeDisk { .. }
            | Step::CreatePool { .. }
            | Step::TakeOverPool { .. }
            | Step::AddSpare { .. }
            | Step::AddVdev { .. }
            | Step::AttachDisk { .. }
            | Step::ReplaceDisk { .. }
            | Step::RollBackWorkload { .. } => true,
            Step::SetSnapshotRetention { from, to } => to
                .iter()
                .any(|(ds, new)| from.get(ds).is_some_and(|old| keeps_fewer(old, new))),
            Step::SetReplication { from, to } => to.pull.iter().any(|new| {
                from.pull
                    .iter()
                    .any(|old| old.name == new.name && keeps_fewer(&old.keep, &new.keep))
            }),
            _ => false,
        }
    }
}

/// `bytes` in the largest unit it is a whole number of, such as `100G`.
pub(crate) fn size(bytes: u64) -> String {
    let (mut n, mut units) = (bytes, ["", "K", "M", "G", "T", "P", "E"].iter());
    let mut unit = units.next().expect("not empty");
    while n >= 1024 && n % 1024 == 0 {
        n /= 1024;
        unit = units.next().expect("a u64 ends at E");
    }
    format!("{n}{unit}")
}

/// Whether going from `old` to `new` destroys snapshots. A kind that is no
/// longer kept is left as it is.
fn keeps_fewer(old: &Keep, new: &Keep) -> bool {
    old.kinds()
        .iter()
        .zip(new.kinds())
        .any(|((_, o), (_, n))| n > 0 && n < *o)
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::WipeDisk {
                disk,
                serial,
                signatures,
                ..
            } => {
                let sigs: Vec<String> = signatures.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "wipe disk {disk} (serial {serial}), destroying: {}",
                    sigs.join(", ")
                )
            }
            Step::CreatePool {
                pool,
                vdev_type,
                devices,
                spares,
                ..
            } => {
                write!(
                    f,
                    "create pool {pool} ({}) on {} disk(s)",
                    vdev_type.as_deref().unwrap_or("stripe"),
                    devices.len()
                )?;
                if !spares.is_empty() {
                    write!(f, " with {} spare(s)", spares.len())?;
                }
                Ok(())
            }
            Step::ImportPool {
                pool,
                guid,
                read_only,
            } => write!(
                f,
                "import pool {pool} (guid {guid}){}",
                if *read_only { " read-only" } else { "" }
            ),
            Step::TakeOverPool {
                pool,
                guid,
                read_only,
            } => write!(
                f,
                "take over pool {pool} (guid {guid}){}: another system used it last and didn't export it; \
                 if that system can still reach its disks, switch it off first, or the pool is destroyed",
                if *read_only { " read-only" } else { "" }
            ),
            Step::AddSpare { pool, device, .. } => {
                write!(f, "add spare {} to pool {pool}", device.display())
            }
            Step::AddVdev {
                pool,
                vdev_type,
                devices,
                disks,
                vdevs,
            } => {
                let kind = vdev_type.as_deref().unwrap_or("single-disk");
                let named: Vec<String> = devices
                    .iter()
                    .zip(disks)
                    .map(|(device, disk)| format!("{} ({disk})", device.display()))
                    .collect();
                write!(
                    f,
                    "add a {kind} vdev to pool {pool} on {}; the pool then has {vdevs} {kind} vdevs",
                    named.join(", ")
                )?;
                if vdev_type.is_some() {
                    write!(f, " of {} disks each", devices.len())?;
                }
                write!(f, "; this can't be undone")
            }
            Step::AttachDisk {
                pool,
                vdev,
                device,
                disk,
                width,
            } => write!(
                f,
                "add {} ({disk}) to {vdev} of pool {pool}, which then has {width} disks; this can't be undone",
                device.display()
            ),
            Step::ReplaceDisk {
                pool,
                old,
                old_disk,
                device,
                disk,
            } => write!(
                f,
                "replace {old} ({}) in pool {pool} with {} ({disk})",
                old_disk.as_deref().unwrap_or("not attached"),
                device.display()
            ),
            Step::CreateDataset {
                dataset,
                properties,
            } => {
                write!(f, "create dataset {dataset}")?;
                if !properties.is_empty() {
                    let p: Vec<String> =
                        properties.iter().map(|(k, v)| format!("{k}={v}")).collect();
                    write!(f, " ({})", p.join(", "))?;
                }
                Ok(())
            }
            Step::CreateVolume {
                volume,
                size: bytes,
                sparse,
                properties,
            } => {
                write!(f, "create volume {volume} of {}", size(*bytes))?;
                if *sparse {
                    write!(f, ", sparse")?;
                }
                let p: Vec<String> = properties.iter().map(|(k, v)| format!("{k}={v}")).collect();
                write!(f, " ({})", p.join(", "))
            }
            Step::GrowVolume { volume, from, to } => {
                write!(f, "grow volume {volume}: {} -> {}", size(*from), size(*to))
            }
            Step::SetProperty {
                dataset,
                property,
                from,
                to,
            } => write!(
                f,
                "set {property} on {dataset}: {} -> {to}",
                from.as_deref().unwrap_or("unset")
            ),
            Step::SetOwner { dataset, from, to } => {
                let want = format!(
                    "{}:{}{}",
                    to.uid,
                    to.gid,
                    to.mode
                        .as_deref()
                        .map(|m| format!(" {m}"))
                        .unwrap_or_default()
                );
                match from {
                    Some((u, g, m)) => {
                        write!(f, "set owner of {dataset}: {u}:{g} {m:04o} -> {want}")
                    }
                    None => write!(f, "set owner of {dataset}: {want}"),
                }
            }
            Step::SetHostname { from, to } => write!(
                f,
                "set hostname: {} -> {to}",
                from.as_deref().unwrap_or("unset")
            ),
            Step::WriteNetworkFile {
                file,
                interface,
                summary,
                ..
            } => write!(f, "configure {interface}: {summary} ({file})"),
            Step::RemoveNetworkFile { file } => write!(f, "remove network file {file}"),
            Step::RestartNetwork => write!(f, "restart systemd-networkd to use the new settings"),
            Step::SetSnapshotRetention { from, to } => {
                let mut changes = Vec::new();
                for (ds, keep) in to {
                    match from.get(ds) {
                        Some(old) if old == keep => {}
                        Some(old) => changes.push(format!("{ds} keeps {keep} (was {old})")),
                        None => changes.push(format!("{ds} keeps {keep}")),
                    }
                }
                for ds in from.keys().filter(|d| !to.contains_key(*d)) {
                    changes.push(format!("{ds} is no longer snapshotted; its snapshots stay"));
                }
                write!(f, "snapshots: {}", changes.join("; "))
            }
            Step::SetProvisioning { from, to } => {
                let mut changes: Vec<String> = to
                    .iter()
                    .filter(|p| !from.contains(p))
                    .map(|p| {
                        let mut s = format!(
                            "{} may make, change and destroy volumes of its own in {}",
                            p.name, p.parent
                        );
                        if !p.hosts.is_empty() {
                            s += &format!(", and offer them to {}", p.hosts.join(", "));
                        }
                        s
                    })
                    .collect();
                changes.extend(
                    from.iter()
                        .filter(|p| !to.iter().any(|t| t.name == p.name))
                        .map(|p| format!("{} may not anymore; its volumes stay", p.name)),
                );
                if changes.is_empty() {
                    changes.push("list them in another order".into());
                }
                write!(f, "provisioning: {}", changes.join("; "))
            }
            Step::SetReplication { from, to } => {
                let mut changes = Vec::new();
                for r in to.allow.iter().filter(|r| !from.allow.contains(r)) {
                    changes.push(format!("{} may fetch {}", r.name, r.datasets.join(", ")));
                }
                for r in &from.allow {
                    if !to.allow.iter().any(|t| t.name == r.name) {
                        changes.push(format!("{} may fetch nothing anymore", r.name));
                    }
                }
                for p in to.pull.iter().filter(|p| !from.pull.contains(p)) {
                    changes.push(format!(
                        "{} fetches {} from {} into {}, keeping {}",
                        p.name,
                        p.datasets.join(", "),
                        p.from,
                        p.into,
                        p.keep
                    ));
                }
                for p in &from.pull {
                    if !to.pull.iter().any(|t| t.name == p.name) {
                        changes.push(format!("{} stops; its copies in {} stay", p.name, p.into));
                    }
                }
                write!(f, "replication: {}", changes.join("; "))
            }
            Step::SetLogDestinations { from, to } => {
                let mut changes = Vec::new();
                for d in to.iter().filter(|d| !from.contains(d)) {
                    let format = match d.format {
                        nook_config::LogFormat::Rfc5424 => "rfc5424",
                        nook_config::LogFormat::JsonLines => "json_lines",
                    };
                    changes.push(format!("send to {} as {format}", d.endpoint));
                }
                for d in from
                    .iter()
                    .filter(|d| !to.iter().any(|t| t.endpoint == d.endpoint))
                {
                    changes.push(format!("stop sending to {}", d.endpoint));
                }
                write!(f, "logs: {}", changes.join("; "))
            }
            Step::SetNfsExports { from, to } => {
                let mut changes = Vec::new();
                for x in to.iter().filter(|x| !from.contains(x)) {
                    let clients: Vec<String> = x
                        .clients
                        .iter()
                        .map(|c| {
                            let access = match c.access {
                                nook_config::Access::Ro => "ro",
                                nook_config::Access::Rw => "rw",
                            };
                            format!("{} {access}", c.hosts)
                        })
                        .collect();
                    let below = if x.children {
                        " and what is below it"
                    } else {
                        ""
                    };
                    changes.push(format!(
                        "export {}{} to {}",
                        x.dataset,
                        below,
                        clients.join(", ")
                    ));
                }
                for x in from
                    .iter()
                    .filter(|x| !to.iter().any(|t| t.dataset == x.dataset))
                {
                    changes.push(format!("stop exporting {}", x.dataset));
                }
                write!(f, "nfs: {}", changes.join("; "))
            }
            Step::SetNvmeShares { from, to } => {
                let mut changes: Vec<String> = to
                    .iter()
                    .filter(|t| !from.contains(t))
                    .map(|t| format!("offer {} to {} as {}", t.volume, t.hosts.join(", "), t.nqn))
                    .collect();
                changes.extend(
                    from.iter()
                        .filter(|t| !to.iter().any(|n| n.nqn == t.nqn))
                        .map(|t| format!("stop offering {}", t.nqn)),
                );
                if changes.is_empty() {
                    changes.push("offer them in another order".into());
                }
                write!(f, "nvme: {}", changes.join("; "))
            }
            Step::SetIscsiShares { from, to } => {
                let mut changes: Vec<String> = to
                    .iter()
                    .filter(|t| !from.contains(t))
                    .map(|t| {
                        let to = t.initiators.join(", ");
                        format!("offer {} to {to} as {}", t.volume, t.iqn)
                    })
                    .collect();
                changes.extend(
                    from.iter()
                        .filter(|t| !to.iter().any(|n| n.iqn == t.iqn))
                        .map(|t| format!("stop offering {}", t.iqn)),
                );
                if changes.is_empty() {
                    changes.push("offer them in another order".into());
                }
                write!(f, "iscsi: {}", changes.join("; "))
            }
            Step::DeployWorkload { from, to } => {
                let w = &to.workload;
                match from {
                    Some(from) => write!(f, "restart workload {}", w.name).and_then(|()| {
                        if from.digest == to.digest {
                            write!(f, " with the same image")
                        } else {
                            write!(f, " with {} ({}, was {})", w.image, to.digest, from.digest)
                        }
                    })?,
                    None => write!(
                        f,
                        "run workload {} from {} ({})",
                        w.name, w.image, to.digest
                    )?,
                }
                if let Some(from) = from {
                    for ds in to.snapshots_after(from) {
                        write!(f, "; snapshot {ds} first")?;
                    }
                }
                if let Some(signer) = &w.signed_by {
                    write!(f, "; must be signed by {signer}")?;
                }
                if !w.command.is_empty() {
                    write!(f, "; running {}", w.command[0])?;
                }
                if !w.args.is_empty() {
                    write!(f, "; with arguments from the config")?;
                }
                if !w.users.is_empty() {
                    write!(f, "; may act as {}", w.users.join(", "))?;
                }
                if let Some(m) = &w.memory {
                    write!(f, "; at most {m} of memory")?;
                }
                for b in &w.bind {
                    let access = match b.access {
                        nook_config::Access::Ro => "ro",
                        nook_config::Access::Rw => "rw",
                    };
                    write!(f, "; {} at {} {access}", b.dataset, b.path)?;
                }
                if w.network == nook_config::WorkloadNetwork::Host {
                    write!(f, "; on the host's network, with any port it opens")?;
                }
                for d in &w.devices {
                    write!(f, "; device {} at {}", d.device, d.path)?;
                }
                for p in &w.ports {
                    let protocol = match p.protocol {
                        nook_config::Protocol::Tcp => "tcp",
                        nook_config::Protocol::Udp => "udp",
                    };
                    write!(f, "; host port {}/{protocol} to {}", p.host, p.container)?;
                }
                if !w.ipv6 {
                    write!(f, "; without IPv6")?;
                }
                for s in &w.shares {
                    write!(f, "; {} shared over SMB as {:?}", s.path, s.name)?;
                }
                for c in &w.capabilities {
                    match c {
                        nook_config::Capability::NetBindService => {
                            write!(f, "; may open ports below 1024")?;
                        }
                        nook_config::Capability::SmbPasswords => {
                            write!(f, "; may read their SMB password hashes")?;
                        }
                    }
                }
                Ok(())
            }
            Step::RollBackWorkload { from, to, restore } => {
                write!(
                    f,
                    "put workload {} back to {} ({}, was {})",
                    to.workload.name, to.workload.image, to.digest, from.digest
                )?;
                for r in restore {
                    let dataset = r.snapshot.split('@').next().unwrap_or_default();
                    write!(
                        f,
                        "; restore {}, destroying everything written to {dataset} since",
                        r.snapshot
                    )?;
                    if !r.destroys.is_empty() {
                        write!(f, " and the later {}", r.destroys.join(", "))?;
                    }
                }
                Ok(())
            }
            Step::RemoveWorkload { name } => {
                write!(f, "stop and remove workload {name}; its datasets stay")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// Problems that stop the plan from being applied at all.
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    /// Identifies these exact steps; required as approval when any step is destructive.
    pub hash: String,
}

impl Plan {
    pub fn new(steps: Vec<Step>, blockers: Vec<String>, warnings: Vec<String>) -> Self {
        let hash = hash_steps(&steps);
        Self {
            steps,
            blockers,
            warnings,
            hash,
        }
    }

    pub fn needs_approval(&self) -> bool {
        self.steps.iter().any(Step::destructive)
    }

    pub fn is_noop(&self) -> bool {
        self.steps.is_empty()
    }

    /// SHA-256 of the steps, hex: what a signed approval covers. `hash` is its start.
    pub fn digest(&self) -> String {
        digest_steps(&self.steps)
    }
}

fn digest_steps(steps: &[Step]) -> String {
    let json = serde_json::to_vec(steps).expect("steps always serialize");
    hex::encode(Sha256::digest(&json))
}

fn hash_steps(steps: &[Step]) -> String {
    digest_steps(steps)[..16].to_string()
}

#[cfg(test)]
mod tests;
