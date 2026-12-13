use tarn_disks::Inventory;
use tarn_zfs::{CreatePool, Zfs};

use crate::{Plan, Step};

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
        run(step, inv, zfs).map_err(|error| ApplyError::StepFailed {
            index,
            step: Box::new(step.clone()),
            error,
        })?;
    }
    Ok(plan.steps.len())
}

fn run(step: &Step, inv: &dyn Inventory, zfs: &dyn Zfs) -> Result<(), String> {
    let z = |r: tarn_zfs::Result<()>| r.map_err(|e| e.to_string());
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
                .find(|d| d.serial.as_deref() == Some(serial.as_str()))
                .ok_or_else(|| format!("disk with serial {serial} is gone"))?;
            if &d.name != disk || &d.path != device {
                return Err(format!(
                    "disk with serial {serial} is now {} at {}, not {disk}; plan again",
                    d.name,
                    d.path.display()
                ));
            }
            inv.wipe(d).map_err(|e| e.to_string())
        }
        Step::CreatePool {
            pool,
            vdev_type,
            devices,
            spares,
            properties,
        } => z(zfs.create_pool(&CreatePool {
            name: pool.clone(),
            vdev_type: vdev_type.clone(),
            devices: devices.clone(),
            spares: spares.clone(),
            properties: properties.clone(),
        })),
        Step::ImportPool {
            guid, read_only, ..
        } => z(zfs.import(*guid, *read_only)),
        Step::AddSpare { pool, device } => z(zfs.add_spare(pool, device)),
        Step::CreateDataset {
            dataset,
            properties,
        } => z(zfs.create_dataset(dataset, properties)),
        Step::SetProperty {
            dataset,
            property,
            to,
            ..
        } => z(zfs.set_property(dataset, property, to)),
    }
}
