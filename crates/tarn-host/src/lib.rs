//! Everything that needs privileges on the host, behind one interface.
//!
//! [`Local`] reads disks and drives ZFS directly. The `tarn-helper` daemon runs
//! it as root and [`serve`]s it on a Unix socket; the network-facing `tarnd`
//! runs unprivileged and talks to it through [`Remote`]. Only fixed operations
//! cross the socket: an apply is re-observed, re-planned and checked against
//! its approval inside the helper, so the caller can't run arbitrary commands.

pub mod metrics;
#[cfg(unix)]
mod socket;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tarn_config::Config;
use tarn_disks::fake::FakeInventory;
use tarn_disks::{Disk, Inventory};
use tarn_plan::{ApplyError, Plan};
use tarn_zfs::fake::FakeZfs;
use tarn_zfs::{Importable, Pool, Zfs};

#[cfg(unix)]
pub use socket::{MAX_REQUEST, Remote, serve};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorKind {
    /// The request or config is invalid.
    Invalid,
    /// The host couldn't be read, or the helper couldn't be reached.
    Unavailable,
    /// The plan is blocked, needs approval, or the approval is stale.
    Precondition,
    /// A step failed partway through an apply.
    Aborted,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct HostError {
    pub kind: ErrorKind,
    pub message: String,
}

impl HostError {
    pub fn new(kind: ErrorKind, message: impl std::fmt::Display) -> Self {
        Self {
            kind,
            message: message.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskInfo {
    pub disk: Disk,
    /// The imported pool the disk is part of, if any.
    pub member_of: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolsInfo {
    pub pools: Vec<Pool>,
    pub importable: Vec<Importable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub plan: Plan,
    pub steps_run: usize,
}

/// The privileged operations, all blocking.
pub trait Host: Send + Sync {
    fn disks(&self) -> Result<Vec<DiskInfo>, HostError>;
    fn pools(&self) -> Result<PoolsInfo, HostError>;
    fn plan(&self, cfg: &Config) -> Result<Plan, HostError>;
    /// Plan again and apply, if `approval` matches when the plan needs one.
    /// `caller` is only recorded in the log.
    fn apply(
        &self,
        cfg: &Config,
        approval: Option<&str>,
        caller: &str,
    ) -> Result<Applied, HostError>;
    /// Prometheus text for disks and pools.
    fn metrics(&self) -> Result<String, HostError>;
}

/// The host itself, or fakes of it.
pub struct Local {
    inv: Arc<dyn Inventory>,
    zfs: Arc<dyn Zfs>,
    /// Serializes plan and apply so an apply always acts on the state it observed.
    lock: Mutex<()>,
}

impl Local {
    pub fn new(inv: Arc<dyn Inventory>, zfs: Arc<dyn Zfs>) -> Self {
        Self {
            inv,
            zfs,
            lock: Mutex::new(()),
        }
    }

    /// Four blank 4 TiB disks sda..sdd (serials FAKE0000..FAKE0003) and no pools.
    pub fn fake() -> Self {
        let disks = (0..4u8)
            .map(|i| {
                let c = char::from(b'a' + i);
                let d = FakeInventory::disk(
                    &format!("sd{c}"),
                    &format!("0x5000c5000000000{c}"),
                    &format!("FAKE000{i}"),
                    4 << 40,
                );
                (d, Vec::new())
            })
            .collect();
        Self::new(
            Arc::new(FakeInventory::new(disks)),
            Arc::new(FakeZfs::new()),
        )
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        // The guarded state is the host, not anything in memory, so a panic
        // while holding the lock leaves nothing to repair.
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn plan_locked(&self, cfg: &Config) -> Result<Plan, HostError> {
        let obs = tarn_plan::observe(cfg, self.inv.as_ref(), self.zfs.as_ref())
            .map_err(|e| HostError::new(ErrorKind::Unavailable, format!("observe host: {e}")))?;
        Ok(tarn_plan::plan(cfg, &obs))
    }
}

fn unavailable(e: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorKind::Unavailable, e)
}

impl Host for Local {
    fn disks(&self) -> Result<Vec<DiskInfo>, HostError> {
        let pools = self.zfs.pools().map_err(unavailable)?;
        let mut members = BTreeMap::new();
        for p in &pools {
            for path in p.status.device_paths() {
                if let Some(d) = self.inv.disk_for_path(Path::new(path)) {
                    members.insert(d, p.name.clone());
                }
            }
        }
        Ok(self
            .inv
            .disks()
            .map_err(unavailable)?
            .into_iter()
            .map(|disk| DiskInfo {
                member_of: members.get(&disk.name).cloned(),
                disk,
            })
            .collect())
    }

    fn pools(&self) -> Result<PoolsInfo, HostError> {
        Ok(PoolsInfo {
            pools: self.zfs.pools().map_err(unavailable)?,
            importable: self.zfs.importable().map_err(unavailable)?,
        })
    }

    fn plan(&self, cfg: &Config) -> Result<Plan, HostError> {
        let _guard = self.guard();
        self.plan_locked(cfg)
    }

    fn apply(
        &self,
        cfg: &Config,
        approval: Option<&str>,
        caller: &str,
    ) -> Result<Applied, HostError> {
        let _guard = self.guard();
        let plan = self.plan_locked(cfg)?;
        match tarn_plan::apply(&plan, approval, self.inv.as_ref(), self.zfs.as_ref()) {
            Ok(steps_run) => {
                tracing::info!(%caller, plan = %plan.hash, steps = steps_run, "applied");
                Ok(Applied { plan, steps_run })
            }
            Err(e) => {
                tracing::warn!(%caller, plan = %plan.hash, error = %e, "apply refused or failed");
                let kind = match e {
                    ApplyError::StepFailed { .. } => ErrorKind::Aborted,
                    _ => ErrorKind::Precondition,
                };
                Err(HostError::new(kind, e))
            }
        }
    }

    fn metrics(&self) -> Result<String, HostError> {
        Ok(metrics::render(
            self.inv.as_ref(),
            self.zfs.as_ref(),
            VERSION,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIRROR: &str = "version: v1alpha1\nstorage:\n  pools:\n    - { name: tank, mode: create, layout: mirror, disks: [ { serial: FAKE0000 }, { serial: FAKE0001 } ] }\n";

    #[test]
    fn apply_needs_the_plans_approval() {
        let host = Local::fake();
        let cfg = Config::from_yaml(MIRROR).unwrap();
        let plan = host.plan(&cfg).unwrap();
        assert!(plan.needs_approval());

        let err = host.apply(&cfg, None, "test").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition);
        let err = host
            .apply(&cfg, Some("0000000000000000"), "test")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition);

        let done = host.apply(&cfg, Some(&plan.hash), "test").unwrap();
        assert_eq!(done.steps_run, 1);
        assert_eq!(done.plan, plan);
        assert!(host.plan(&cfg).unwrap().is_noop());

        let disks = host.disks().unwrap();
        let sda = disks.iter().find(|d| d.disk.name == "sda").unwrap();
        assert_eq!(sda.member_of.as_deref(), Some("tank"));
        assert_eq!(host.pools().unwrap().pools.len(), 1);
        assert!(
            host.metrics()
                .unwrap()
                .contains("tarn_pool_healthy{pool=\"tank\"} 1")
        );
    }
}
