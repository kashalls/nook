use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tarn_config::{Config, DiskRef};
use tarn_disks::{Disk, Inventory, Signature};
use tarn_zfs::{Importable, Pool, PropValue, Zfs};

use crate::System;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDisk {
    pub disk: Disk,
    /// Probed only for disks the config claims or names for wiping.
    pub signatures: Option<Result<Vec<Signature>, String>>,
    /// The imported pool this disk is part of, if any.
    pub member_of: Option<String>,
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
    /// Every dataset in each configured, imported pool.
    pub datasets: BTreeMap<String, Vec<String>>,
    /// Current values of configured properties on configured datasets that exist.
    pub properties: BTreeMap<String, BTreeMap<String, PropValue>>,
    #[serde(default)]
    pub hostname: Option<String>,
    /// Tarn's networkd files, by file name.
    #[serde(default)]
    pub network_files: BTreeMap<String, String>,
    /// The snapshot policies the helper follows.
    #[serde(default)]
    pub snapshot_retention: BTreeMap<String, tarn_config::Keep>,
    /// Where the journal is sent.
    #[serde(default)]
    pub log_destinations: Vec<tarn_config::LogDestination>,
    /// The NFS exports last applied.
    #[serde(default)]
    pub nfs_exports: Vec<tarn_config::NfsExport>,
}

#[derive(Debug, thiserror::Error)]
pub enum ObserveError {
    #[error("list disks: {0}")]
    Disks(#[from] std::io::Error),
    #[error("{0}")]
    Zfs(#[from] tarn_zfs::Error),
    #[error("read the network settings: {0}")]
    Network(std::io::Error),
    #[error("read the snapshot policies: {0}")]
    Snapshots(std::io::Error),
    #[error("read the log destinations: {0}")]
    Logging(std::io::Error),
    #[error("read the NFS exports: {0}")]
    Nfs(std::io::Error),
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
    for p in &pools {
        for path in p.status.device_paths() {
            if let Some(d) = inv.disk_for_path(Path::new(path)) {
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
        .flat_map(|p| p.disks.iter().chain(&p.spares))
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
                exported_member_of: exported.get(&disk.name).cloned(),
                disk,
                signatures,
            }
        })
        .collect();

    let mut datasets = BTreeMap::new();
    let mut properties = BTreeMap::new();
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
                properties.insert(ds.name.clone(), zfs.properties(&ds.name, &keys)?);
            }
        }
        datasets.insert(pool.name.clone(), names);
    }

    Ok(Observed {
        disks,
        pools,
        importable,
        datasets,
        properties,
        hostname: sys.hostname().ok(),
        network_files: sys.network_files().map_err(ObserveError::Network)?,
        snapshot_retention: sys.snapshot_retention().map_err(ObserveError::Snapshots)?,
        log_destinations: sys.log_destinations().map_err(ObserveError::Logging)?,
        nfs_exports: sys.nfs_exports().map_err(ObserveError::Nfs)?,
    })
}
