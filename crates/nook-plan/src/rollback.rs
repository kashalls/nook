//! Going back to what a workload ran before its last update.

use nook_config::{Deployment, Workload};
use nook_zfs::Zfs;

use crate::{Plan, Restore, Step, System};

/// The plan to undo the last update of the workload `name`, for approval like
/// any other. Only its image and its data go back; the rest of its config stays.
pub fn plan_rollback(name: &str, zfs: &dyn Zfs, sys: &dyn System) -> Result<Plan, String> {
    let blocked = |why: String| Ok(Plan::new(vec![], vec![why], vec![]));
    let from = sys
        .workloads()
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|d| d.workload.name == name)
        .ok_or_else(|| format!("there is no workload {name:?}"))?;
    let previous = sys.previous(name).map_err(|e| e.to_string())?;
    let Some(previous) = previous.filter(|p| p.digest != from.digest) else {
        return blocked(format!("workload {name} has no update to go back from"));
    };
    let mut warnings = Vec::new();
    let mut restore = Vec::new();
    for snapshot in previous.snapshots {
        let dataset = snapshot.split('@').next().unwrap_or_default();
        if !from.workload.bind.iter().any(|b| b.dataset == dataset) {
            warnings.push(format!(
                "workload {name} doesn't use {dataset} any more, so it stays as it is"
            ));
            continue;
        }
        let all = zfs.snapshots(dataset).map_err(|e| e.to_string())?;
        let Some(at) = all.iter().position(|s| s.name == snapshot) else {
            return blocked(format!("snapshot {snapshot} doesn't exist any more"));
        };
        let destroys: Vec<String> = all[at + 1..].iter().map(|s| s.name.clone()).collect();
        let points = zfs.points(dataset).map_err(|e| e.to_string())?;
        let guid = |name: &String| points.iter().find(|p| &p.name == name).map(|p| p.guid);
        let found = std::iter::once(&snapshot).chain(&destroys).map(guid);
        let Some(guids) = found.collect() else {
            return blocked(format!(
                "the snapshots of {dataset} are changing; plan again"
            ));
        };
        restore.push(Restore {
            snapshot,
            destroys,
            guids,
        });
    }
    let to = Deployment {
        workload: Workload {
            image: previous.image,
            ..from.workload.clone()
        },
        digest: previous.digest,
        ..from.clone()
    };
    let step = Step::RollBackWorkload {
        from: Box::new(from),
        to: Box::new(to),
        restore,
    };
    Ok(Plan::new(vec![step], vec![], warnings))
}
