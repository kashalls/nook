use std::time::{SystemTime, UNIX_EPOCH};

use nook_config::{Deployment, IscsiDevice, IscsiTarget, NvmeDevice, NvmeTarget, Previous};
use nook_disks::Inventory;
use nook_zfs::{CreatePool, Zfs};

use crate::time::stamp;
use crate::{Plan, Restore, Step, System};

/// The GUID that a volume's identity on the network comes from.
fn number(zfs: &dyn Zfs, volume: &str, property: &str) -> Result<u64, String> {
    zfs.properties(volume, &[property.to_string()])
        .map_err(|e| e.to_string())?
        .remove(property)
        .and_then(|v| v.value.parse().ok())
        .ok_or_else(|| format!("{volume} has no {property}"))
}

fn guid(zfs: &dyn Zfs, volume: &str) -> Result<u64, String> {
    number(zfs, volume, "guid")
}

/// How many snapshots from before updates each workload keeps of a dataset.
const KEEP: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum ApplyError {
    #[error("plan is blocked:\n{}", .0.iter().map(|b| format!("  - {b}")).collect::<Vec<_>>().join("\n"))]
    Blocked(Vec<String>),
    #[error("plan {hash} has destructive steps; review it, then apply with approval {hash}")]
    NeedsApproval { hash: String },
    #[error(
        "approval {given} does not match the current plan {current}; the host or config changed since it was planned"
    )]
    StaleApproval { given: String, current: String },
    #[error("step {} failed ({step}): {error}; {index} earlier step(s) completed", index + 1)]
    StepFailed {
        index: usize,
        step: Box<Step>,
        error: String,
    },
}

/// Execute a plan computed from the current state. Stops at the first failing step.
/// Returns the number of steps run.
pub fn apply(
    plan: &Plan,
    approval: Option<&str>,
    inv: &dyn Inventory,
    zfs: &dyn Zfs,
    sys: &dyn System,
) -> Result<usize, ApplyError> {
    if !plan.blockers.is_empty() {
        return Err(ApplyError::Blocked(plan.blockers.clone()));
    }
    match approval {
        Some(given) if given != plan.hash => {
            return Err(ApplyError::StaleApproval {
                given: given.to_string(),
                current: plan.hash.clone(),
            });
        }
        None if plan.needs_approval() => {
            return Err(ApplyError::NeedsApproval {
                hash: plan.hash.clone(),
            });
        }
        _ => {}
    }
    for (index, step) in plan.steps.iter().enumerate() {
        run(step, inv, zfs, sys).map_err(|error| ApplyError::StepFailed {
            index,
            step: Box::new(step.clone()),
            error,
        })?;
    }
    Ok(plan.steps.len())
}

/// An export removes empty mount points, and a read-only pool can't have them
/// back, so its datasets mount as far as they can.
fn mount_imported(zfs: &dyn Zfs, pool: &str, read_only: bool) -> Result<(), String> {
    let mounted = zfs.mount(pool).map_err(|e| e.to_string());
    if read_only { Ok(()) } else { mounted }
}

fn run(step: &Step, inv: &dyn Inventory, zfs: &dyn Zfs, sys: &dyn System) -> Result<(), String> {
    let z = |r: nook_zfs::Result<()>| r.map_err(|e| e.to_string());
    let s = |r: std::io::Result<()>| r.map_err(|e| e.to_string());
    match step {
        Step::WipeDisk {
            disk,
            serial,
            device,
            ..
        } => {
            // Re-resolve right before writing: kernel names can move between plan and apply.
            let disks = inv.disks().map_err(|e| e.to_string())?;
            let d = disks
                .iter()
                .find(|d| &d.name == disk && d.serial.as_deref() == Some(serial.as_str()))
                .ok_or_else(|| format!("{disk} no longer has serial {serial}; plan again"))?;
            if &d.path != device {
                return Err(format!(
                    "{disk} is now at {}, not {}; plan again",
                    d.path.display(),
                    device.display()
                ));
            }
            inv.wipe(d).map_err(|e| e.to_string())
        }
        Step::CreatePool {
            pool,
            vdev_type,
            devices,
            disks,
            spares,
            spare_disks,
            properties,
            root_properties,
        } => {
            for (device, disk) in devices
                .iter()
                .zip(disks)
                .chain(spares.iter().zip(spare_disks))
            {
                same_disk(inv, device, disk)?;
            }
            z(zfs.create_pool(&CreatePool {
                name: pool.clone(),
                vdev_type: vdev_type.clone(),
                devices: devices.clone(),
                spares: spares.clone(),
                properties: properties.clone(),
                root_properties: root_properties.clone(),
            }))
        }
        Step::ImportPool {
            pool,
            guid,
            read_only,
        } => {
            z(zfs.import(*guid, *read_only))?;
            mount_imported(zfs, pool, *read_only)
        }
        Step::TakeOverPool {
            pool,
            guid,
            read_only,
        } => {
            z(zfs.take_over(*guid, *read_only))?;
            mount_imported(zfs, pool, *read_only)
        }
        Step::AddSpare { pool, device, disk } => {
            same_disk(inv, device, disk)?;
            z(zfs.add_spare(pool, device))
        }
        Step::AddVdev {
            pool,
            vdev_type,
            devices,
            disks,
            ..
        } => {
            for (device, disk) in devices.iter().zip(disks) {
                same_disk(inv, device, disk)?;
            }
            z(zfs.add_vdev(pool, vdev_type.as_deref(), devices))
        }
        Step::AttachDisk {
            pool,
            vdev,
            device,
            disk,
            ..
        } => {
            same_disk(inv, device, disk)?;
            z(zfs.attach(pool, vdev, device))
        }
        Step::ReplaceDisk {
            pool,
            old,
            device,
            disk,
            ..
        } => {
            same_disk(inv, device, disk)?;
            z(zfs.replace(pool, old, device))
        }
        Step::CreateDataset {
            dataset,
            properties,
        } => z(zfs.create_dataset(dataset, properties)),
        Step::CreateVolume {
            volume,
            size,
            sparse,
            properties,
        } => z(zfs.create_volume(volume, *size, *sparse, properties)),
        Step::GrowVolume { volume, from, to } => {
            // Setting a size below the one it has would cut off data.
            // The host's lock keeps Nook's own resizes out until it is set. ZFS
            // can't be told only to grow, so one made by hand could still come
            // in between.
            let now = number(zfs, volume, "volsize")?;
            if now != *from {
                return Err(format!(
                    "{volume} is no longer {from} bytes but {now}; plan again"
                ));
            }
            // Noted first: once the volume has grown, no plan has a step for
            // it, so this is how a refresh that fails gets another try.
            s(sys.owe_nvme_refresh())?;
            z(zfs.set_property(volume, "volsize", &to.to_string()))?;
            s(sys.refresh_nvme())
        }
        Step::SetNvmeShares { to, .. } => {
            let device = |target: &NvmeTarget| {
                let guid = guid(zfs, &target.volume)?;
                let target = target.clone();
                Ok(NvmeDevice { target, guid })
            };
            let devices: Vec<_> = to.iter().map(device).collect::<Result<_, String>>()?;
            s(sys.set_nvme_devices(&devices))
        }
        Step::SetIscsiShares { to, .. } => {
            let device = |target: &IscsiTarget| {
                let guid = guid(zfs, &target.volume)?;
                let target = target.clone();
                Ok(IscsiDevice { target, guid })
            };
            let devices: Vec<_> = to.iter().map(device).collect::<Result<_, String>>()?;
            s(sys.set_iscsi_devices(&devices))
        }
        Step::SetProperty {
            dataset,
            property,
            to,
            ..
        } => {
            z(zfs.set_property(dataset, property, to))?;
            if matches!(property.as_str(), "mountpoint" | "canmount") {
                // ZFS itself only moves a mount that was there before.
                z(zfs.mount(dataset.split('/').next().unwrap_or(dataset)))?;
            }
            Ok(())
        }
        Step::SetHostname { to, .. } => s(sys.set_hostname(to)),
        Step::WriteNetworkFile { file, content, .. } => s(sys.write_network_file(file, content)),
        Step::RemoveNetworkFile { file } => s(sys.remove_network_file(file)),
        Step::RestartNetwork => s(sys.restart_network()),
        Step::SetSnapshotRetention { to, .. } => s(sys.set_snapshot_retention(to)),
        Step::SetReplication { to, .. } => s(sys.set_replication(to)),
        Step::SetProvisioning { to, .. } => s(sys.set_provisioners(to)),
        Step::SetLogDestinations { to, .. } => s(sys.set_log_destinations(to)),
        Step::SetOwner { dataset, to, .. } => {
            let path = crate::observe::mounted_at(zfs, dataset)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("{dataset} is not mounted"))?;
            s(sys.set_owner(&path, to.uid, to.gid, to.mode_bits()))
        }
        Step::DeployWorkload { from, to } => {
            if step.downloads_first() {
                sys.stage_workload(to)
                    .map_err(|e| format!("{e}; {} is as it was", to.workload.name))?;
            }
            let update = from.as_ref().filter(|from| from.digest != to.digest);
            if let Some(from) = update {
                before_update(from, to, zfs, sys)?;
            }
            s(sys.deploy_workload(to))?;
            for ds in update.map(|from| to.snapshots_after(from)).iter().flatten() {
                // One that can't be destroyed now goes after the next update.
                let _ = prune(&to.workload.name, ds, zfs);
            }
            Ok(())
        }
        Step::RollBackWorkload { to, restore, .. } => {
            let name = &to.workload.name;
            sys.stage_workload(to)
                .map_err(|e| format!("{e}; {name} is as it was"))?;
            put_back(name, restore, zfs, sys)?;
            s(sys.deploy_workload(to))?;
            s(sys.set_previous(name, None))
        }
        Step::RemoveWorkload { name } => s(sys.remove_workload(name)),
        Step::SetNfsExports { to, .. } => {
            let mut paths = Vec::new();
            for x in to {
                let mp = zfs
                    .properties(&x.dataset, &["mountpoint".to_string()])
                    .map_err(|e| e.to_string())?
                    .remove("mountpoint")
                    .map(|v| v.value)
                    .unwrap_or_default();
                if !mp.starts_with('/') {
                    return Err(format!(
                        "{} has mountpoint {mp:?}; NFS needs it mounted at a path",
                        x.dataset
                    ));
                }
                paths.push((mp, x));
            }
            s(sys.set_nfs_exports(to, &crate::system::exports_file(&paths)))
        }
    }
}

fn update_prefix(workload: &str, dataset: &str) -> String {
    format!("{dataset}@nook-update-{workload}-")
}

/// Record what a workload runs before `to` replaces it and, if it has datasets
/// to snapshot, stop it and do that. If that fails, it runs again as it was.
fn before_update(
    from: &Deployment,
    to: &Deployment,
    zfs: &dyn Zfs,
    sys: &dyn System,
) -> Result<(), String> {
    let name = &to.workload.name;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let previous = Previous {
        image: from.workload.image.clone(),
        digest: from.digest.clone(),
        snapshots: to
            .snapshots_after(from)
            .iter()
            .map(|ds| format!("{}{}", update_prefix(name, ds), stamp(now)))
            .collect(),
    };
    let record = || {
        sys.set_previous(name, Some(&previous))
            .map_err(|e| e.to_string())
    };
    if previous.snapshots.is_empty() {
        return record();
    }
    sys.stop_workload(name)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            previous
                .snapshots
                .iter()
                .try_for_each(|s| zfs.snapshot(s).map_err(|e| e.to_string()))
        })
        .and_then(|()| record())
        .map_err(|e| start_again(name, &e, sys))
}

/// Run a workload as it was, because of `error`.
fn start_again(name: &str, error: &str, sys: &dyn System) -> String {
    match sys.start_workload(name) {
        Ok(()) => format!("{error}; {name} runs as before"),
        Err(start) => format!("{error}; and {name} couldn't be started again: {start}"),
    }
}

/// Whether `r` can still be carried out, as far as can be told without
/// destroying anything.
fn check(r: &Restore, zfs: &dyn Zfs) -> Result<(), String> {
    let dataset = r.snapshot.split('@').next().unwrap_or_default();
    // One listing, so that nothing comes or goes between what is compared.
    let points = zfs.points(dataset).map_err(|e| e.to_string())?;
    let taken = (points.iter().find(|p| p.name == r.snapshot))
        .ok_or_else(|| format!("snapshot {} doesn't exist any more", r.snapshot))?;
    let mut later = Vec::new();
    for p in points.iter().filter(|p| p.txg > taken.txg) {
        if p.name.contains('#') {
            return Err(format!(
                "{} is later than the snapshot, so ZFS can't go back past it",
                p.name
            ));
        }
        later.push((p.name.as_str(), p.guid));
    }
    let mut approved: Vec<(&str, u64)> = (r.destroys.iter().map(String::as_str))
        .zip(r.guids.iter().skip(1).copied())
        .collect();
    later.sort_unstable();
    approved.sort_unstable();
    if r.guids.first() != Some(&taken.guid)
        || r.guids.len() != r.destroys.len() + 1
        || later != approved
    {
        return Err(format!(
            "the snapshots of {dataset} changed since the plan; plan again"
        ));
    }
    let keys = ["userrefs".to_string(), "clones".to_string()];
    for snapshot in &r.destroys {
        let found = zfs.properties(snapshot, &keys).map_err(|e| e.to_string())?;
        let value = |key: &str| found.get(key).map_or("", |v| v.value.as_str());
        if !matches!(value("userrefs"), "" | "0" | "-") {
            return Err(format!("{snapshot} is held, so it can't be destroyed"));
        }
        if !matches!(value("clones"), "" | "-") {
            return Err(format!("{snapshot} has clones, so it can't be destroyed"));
        }
    }
    Ok(())
}

/// Stop a workload and put its datasets back. It only runs again if that fails
/// before any data changed.
fn put_back(
    name: &str,
    restore: &[Restore],
    zfs: &dyn Zfs,
    sys: &dyn System,
) -> Result<(), String> {
    sys.stop_workload(name)
        .map_err(|e| start_again(name, &e.to_string(), sys))?;
    // All of them before the first is touched: destroying can't be undone.
    restore
        .iter()
        .try_for_each(|r| check(r, zfs))
        .map_err(|e| start_again(name, &e, sys))?;
    for (i, r) in restore.iter().enumerate() {
        // One at a time, and a rollback that refuses to destroy more, so that
        // a snapshot taken after the plan was approved isn't lost.
        r.destroys
            .iter()
            .try_for_each(|s| zfs.destroy_snapshot(s))
            .and_then(|()| zfs.rollback(&r.snapshot))
            .map_err(|e| match i {
                0 => start_again(name, &e.to_string(), sys),
                _ => format!("{e}; {name} is stopped, because only part of its data is restored"),
            })?;
    }
    Ok(())
}

/// Destroy all but the newest snapshots from before a workload's updates.
fn prune(workload: &str, dataset: &str, zfs: &dyn Zfs) -> nook_zfs::Result<()> {
    let prefix = update_prefix(workload, dataset);
    let ours: Vec<String> = zfs
        .snapshots(dataset)?
        .into_iter()
        .map(|s| s.name)
        // The time has no hyphen, but the name of another workload can go on
        // with one after this workload's.
        .filter(|n| n.strip_prefix(&prefix).is_some_and(|t| !t.contains('-')))
        .collect();
    let excess = ours.len().saturating_sub(KEEP);
    ours.iter()
        .take(excess)
        .try_for_each(|n| zfs.destroy_snapshot(n))
}

/// Check that a device path still leads to the disk it did when planned:
/// by-id links can be retargeted between plan and apply.
fn same_disk(inv: &dyn Inventory, device: &std::path::Path, disk: &str) -> Result<(), String> {
    match inv.disk_for_path(device) {
        Some(now) if now == disk => Ok(()),
        Some(now) => Err(format!(
            "{} now points at {now}, not {disk}; plan again",
            device.display()
        )),
        None => Err(format!(
            "{} no longer resolves to a disk; plan again",
            device.display()
        )),
    }
}
