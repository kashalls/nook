use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nook_config::{Config, DiskRef};
use nook_disks::{Disk, Inventory, Signature};
use nook_zfs::{Importable, Pool, PropValue, Zfs};
use serde::{Deserialize, Serialize};

use crate::System;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDisk {
    pub disk: Disk,
    /// Probed only for disks the config claims or names for wiping.
    pub signatures: Option<Result<Vec<Signature>, String>>,
    /// The imported pool this disk is part of, if any.
    pub member_of: Option<String>,
    /// What that pool calls this disk's devices.
    #[serde(default)]
    pub member_devices: Vec<String>,
    /// The exported pool (name, guid) this disk is listed in, if any.
    #[serde(default)]
    pub exported_member_of: Option<(String, u64)>,
}

/// Everything the planner needs to know about a host, gathered read-only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed {
    pub disks: Vec<ObservedDisk>,
    pub pools: Vec<Pool>,
    pub importable: Vec<Importable>,
    /// Filesystems of the config's pools that Nook won't mount, and why.
    pub unmounted: BTreeMap<String, Vec<(String, String)>>,
    /// Every dataset in each configured, imported pool.
    pub datasets: BTreeMap<String, Vec<String>>,
    /// Current values of configured properties on configured datasets that exist.
    pub properties: BTreeMap<String, BTreeMap<String, PropValue>>,
    #[serde(default)]
    pub hostname: Option<String>,
    /// Nook's networkd files, by file name.
    #[serde(default)]
    pub network_files: BTreeMap<String, String>,
    /// The snapshot policies the helper follows.
    #[serde(default)]
    pub snapshot_retention: BTreeMap<String, nook_config::Keep>,
    /// Who may fetch from this host, and what it fetches.
    #[serde(default)]
    pub replication: nook_config::Replication,
    /// Who may make volumes of their own.
    #[serde(default)]
    pub provisioners: Vec<nook_config::Provisioner>,
    /// Where the journal is sent.
    #[serde(default)]
    pub log_destinations: Vec<nook_config::LogDestination>,
    /// The NFS exports last applied.
    #[serde(default)]
    pub nfs_exports: Vec<nook_config::NfsExport>,
    /// The volumes last offered over NVMe/TCP.
    #[serde(default)]
    pub nvme: Vec<nook_config::NvmeTarget>,
    /// The volumes last offered over iSCSI.
    #[serde(default)]
    pub iscsi: Vec<nook_config::IscsiTarget>,
    #[serde(default)]
    pub workloads: Vec<nook_config::Deployment>,
    /// Owner, group and permission bits of mounted datasets that name an owner.
    #[serde(default)]
    pub owners: BTreeMap<String, (u32, u32, u32)>,
}

#[derive(Debug, thiserror::Error)]
pub enum ObserveError {
    #[error("list disks: {0}")]
    Disks(#[from] std::io::Error),
    #[error("{0}")]
    Zfs(#[from] nook_zfs::Error),
    #[error("read the network settings: {0}")]
    Network(std::io::Error),
    #[error("read what is replicated: {0}")]
    Replication(std::io::Error),
    #[error("read the snapshot policies: {0}")]
    Snapshots(std::io::Error),
    #[error("read the log destinations: {0}")]
    Logging(std::io::Error),
    #[error("read the NFS exports: {0}")]
    Nfs(std::io::Error),
    #[error("read the NVMe shares: {0}")]
    Nvme(std::io::Error),
    #[error("read the iSCSI shares: {0}")]
    Iscsi(std::io::Error),
    #[error("read the provisioners: {0}")]
    Provisioning(std::io::Error),
    #[error("read the workloads: {0}")]
    Workloads(std::io::Error),
    #[error("read the owner of {0}: {1}")]
    Owner(String, std::io::Error),
}

pub(crate) fn matches(d: &Disk, r: &DiskRef) -> bool {
    match (&r.wwn, &r.serial) {
        (Some(w), _) => d.matches_wwn(w),
        (None, Some(s)) => d.matches_serial(s),
        (None, None) => false,
    }
}

pub fn observe(
    cfg: &Config,
    inv: &dyn Inventory,
    zfs: &dyn Zfs,
    sys: &dyn System,
) -> Result<Observed, ObserveError> {
    let pools = zfs.pools()?;
    let importable = zfs.importable()?;

    let mut member: BTreeMap<String, String> = BTreeMap::new();
    let mut devices: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in &pools {
        for path in p.status.device_paths() {
            if let Some(d) = inv.disk_for_path(Path::new(path)) {
                devices.entry(d.clone()).or_default().push(path.into());
                member.insert(d, p.name.clone());
            }
        }
    }

    let mut exported: BTreeMap<String, (String, u64)> = BTreeMap::new();
    for p in &importable {
        for dev in &p.devices {
            let candidates = if dev.starts_with('/') {
                vec![PathBuf::from(dev)]
            } else {
                vec![
                    Path::new("/dev/disk/by-id").join(dev),
                    Path::new("/dev").join(dev),
                ]
            };
            if let Some(d) = candidates.iter().find_map(|c| inv.disk_for_path(c)) {
                exported.insert(d, (p.name.clone(), p.guid));
            }
        }
    }

    let refs: Vec<&DiskRef> = cfg
        .storage
        .pools
        .iter()
        .flat_map(|p| p.data_disks().chain(&p.spares))
        .collect();
    let wipe: BTreeSet<&str> = cfg.storage.wipe.iter().map(|w| w.serial.as_str()).collect();

    let disks = inv
        .disks()?
        .into_iter()
        .map(|disk| {
            let claimed = refs.iter().any(|r| matches(&disk, r))
                || disk.serial.as_deref().is_some_and(|s| wipe.contains(s));
            let signatures = claimed.then(|| inv.signatures(&disk).map_err(|e| e.to_string()));
            ObservedDisk {
                member_of: member.get(&disk.name).cloned(),
                member_devices: devices.remove(&disk.name).unwrap_or_default(),
                exported_member_of: exported.get(&disk.name).cloned(),
                disk,
                signatures,
            }
        })
        .collect();

    let mut datasets = BTreeMap::new();
    let mut unmounted = BTreeMap::new();
    // What to ask ZFS, by the properties wanted, so that all who want the same
    // ones are asked about at once.
    let mut wanted: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    let mut owned = Vec::new();
    for pool in &cfg.storage.pools {
        if !pools.iter().any(|p| p.name == pool.name) {
            continue;
        }
        let names = zfs.datasets(&pool.name)?;
        for ds in cfg
            .storage
            .datasets
            .iter()
            .filter(|d| d.pool() == pool.name)
        {
            if names.contains(&ds.name) && !ds.properties.is_empty() {
                let keys: Vec<String> = ds.properties.keys().cloned().collect();
                wanted.entry(keys).or_default().push(ds.name.clone());
            }
            if names.contains(&ds.name) && ds.owner.is_some() {
                owned.push(ds.name.clone());
            }
        }
        for v in &cfg.storage.volumes {
            if v.pool() == pool.name && names.contains(&v.name) {
                let keys: Vec<String> = v
                    .properties
                    .keys()
                    .map(String::as_str)
                    .chain(["volsize", "volblocksize", "volmode", "refreservation"])
                    .map(Into::into)
                    .collect();
                wanted.entry(keys).or_default().push(v.name.clone());
            }
        }
        datasets.insert(pool.name.clone(), names);
        unmounted.insert(pool.name.clone(), zfs.unmounted(&pool.name)?);
    }

    let mut properties = BTreeMap::new();
    for (keys, names) in &wanted {
        properties.extend(zfs.properties_of(names, keys)?);
    }
    let mut owners = BTreeMap::new();
    for (name, p) in zfs.properties_of(&owned, &MOUNT.map(String::from))? {
        if let Some(path) = mount_path(&p) {
            let o = sys
                .owner(&path)
                .map_err(|e| ObserveError::Owner(path.clone(), e))?;
            owners.insert(name, o);
        }
    }

    Ok(Observed {
        disks,
        pools,
        importable,
        unmounted,
        datasets,
        properties,
        hostname: sys.hostname().ok(),
        network_files: sys.network_files().map_err(ObserveError::Network)?,
        snapshot_retention: sys.snapshot_retention().map_err(ObserveError::Snapshots)?,
        replication: sys.replication().map_err(ObserveError::Replication)?,
        provisioners: sys.provisioners().map_err(ObserveError::Provisioning)?,
        log_destinations: sys.log_destinations().map_err(ObserveError::Logging)?,
        nfs_exports: sys.nfs_exports().map_err(ObserveError::Nfs)?,
        nvme: (sys.nvme_devices().map_err(ObserveError::Nvme)?.into_iter())
            .map(|d| d.target)
            .collect(),
        iscsi: (sys
            .iscsi_devices()
            .map_err(ObserveError::Iscsi)?
            .into_iter())
        .map(|d| d.target)
        .collect(),
        workloads: sys.workloads().map_err(ObserveError::Workloads)?,
        owners,
    })
}

/// The properties that say where a dataset is mounted.
const MOUNT: [&str; 2] = ["mounted", "mountpoint"];

fn mount_path(p: &BTreeMap<String, PropValue>) -> Option<String> {
    let get = |k: &str| p.get(k).map(|v| v.value.as_str()).unwrap_or_default();
    (get("mounted") == "yes" && get("mountpoint").starts_with('/'))
        .then(|| get("mountpoint").to_string())
}

/// Where `dataset` is mounted, if it is.
pub fn mounted_at(zfs: &dyn Zfs, dataset: &str) -> Result<Option<String>, nook_zfs::Error> {
    let p = zfs.properties(dataset, &MOUNT.map(String::from))?;
    Ok(mount_path(&p))
}
