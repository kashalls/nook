//! Everything that needs privileges on the host, behind one interface.
//!
//! [`Local`] reads disks and drives ZFS directly. The `tarn-helper` daemon runs
//! it as root and [`serve`]s it on a Unix socket; the network-facing `tarnd`
//! runs unprivileged and talks to it through [`Remote`]. Only fixed operations
//! cross the socket: an apply is re-observed and re-planned inside the helper,
//! and runs only with an admin's signature over those exact steps, so the
//! caller can neither run arbitrary commands nor approve changes itself.

pub mod metrics;
#[cfg(unix)]
mod socket;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tarn_config::Config;
use tarn_disks::fake::FakeInventory;
use tarn_disks::{Disk, Inventory};
use tarn_pki::approval::{Approval, Refused, Verifier};
use tarn_plan::{ApplyError, Plan};
use tarn_zfs::fake::FakeZfs;
use tarn_zfs::{Importable, Pool, Zfs};

#[cfg(unix)]
pub use socket::{MAX_REQUEST, Remote, serve};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// This host's name, as approvals name it.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "tarn".into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorKind {
    /// The request or config is invalid.
    Invalid,
    /// The host couldn't be read, or the helper couldn't be reached.
    Unavailable,
    /// The plan is blocked, needs approval, or the approval is stale or expired.
    Precondition,
    /// The approval isn't signed by an admin of this host.
    Denied,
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
    /// Plan again and apply, if `approval` is an admin's signature over the
    /// plan's steps. A plan that changes nothing needs none. `caller` is only
    /// recorded in the log.
    fn apply(
        &self,
        cfg: &Config,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError>;
    /// Prometheus text for disks and pools.
    fn metrics(&self) -> Result<String, HostError>;
}

/// The host itself, or fakes of it.
pub struct Local {
    inv: Arc<dyn Inventory>,
    zfs: Arc<dyn Zfs>,
    approvals: Verifier,
    /// Serializes plan and apply so an apply always acts on the state it observed.
    lock: Mutex<()>,
}

impl Local {
    pub fn new(inv: Arc<dyn Inventory>, zfs: Arc<dyn Zfs>, approvals: Verifier) -> Self {
        Self {
            inv,
            zfs,
            approvals,
            lock: Mutex::new(()),
        }
    }

    /// Four blank 4 TiB disks sda..sdd (serials FAKE0000..FAKE0003) and no pools.
    pub fn fake(approvals: Verifier) -> Self {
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
            approvals,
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
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError> {
        let _guard = self.guard();
        let plan = self.plan_locked(cfg)?;
        let mut signer = None;
        if plan.blockers.is_empty() && !plan.is_noop() {
            let refused = |e: Refused| {
                tracing::warn!(%caller, plan = %plan.hash, error = %e, "approval refused");
                let kind = match e {
                    Refused::Expired | Refused::TooLong | Refused::Stale => ErrorKind::Precondition,
                    _ => ErrorKind::Denied,
                };
                HostError::new(kind, e)
            };
            let a = approval.ok_or_else(|| {
                HostError::new(
                    ErrorKind::Precondition,
                    format!(
                        "plan {} changes the host; applying it needs an admin's signed approval",
                        plan.hash
                    ),
                )
            })?;
            signer = Some(
                self.approvals
                    .verify(a, &plan.digest(), SystemTime::now())
                    .map_err(refused)?,
            );
        }
        // The signature covers these exact steps, which includes the plan's own approval.
        match tarn_plan::apply(
            &plan,
            Some(&plan.hash),
            self.inv.as_ref(),
            self.zfs.as_ref(),
        ) {
            Ok(steps_run) => {
                tracing::info!(%caller, signer = signer.as_deref().unwrap_or("-"), plan = %plan.hash, steps = steps_run, "applied");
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
pub(crate) mod tests {
    use super::*;
    use rustls_pki_types::pem::PemObject;
    use tarn_pki::approval::{LIFETIME, deadline, sign};
    use tarn_pki::{Bundle, generate};

    pub(crate) const MIRROR: &str = "version: v1alpha1\nstorage:\n  pools:\n    - { name: tank, mode: create, layout: mirror, disks: [ { serial: FAKE0000 }, { serial: FAKE0001 } ] }\n";

    pub(crate) fn pki() -> Bundle {
        generate(&["localhost".into()], "alice", 30, 30).unwrap()
    }

    pub(crate) fn fake(pki: &Bundle) -> Local {
        Local::fake(Verifier::new(pki.ca.cert.as_bytes(), "nas").unwrap())
    }

    pub(crate) fn approve(pki: &Bundle, plan: &Plan) -> Approval {
        let not_after = deadline(LIFETIME);
        Approval {
            digest: plan.digest(),
            host: "nas".into(),
            not_after,
            signature: sign(&pki.client.key, &plan.digest(), "nas", not_after).unwrap(),
            cert: rustls_pki_types::CertificateDer::from_pem_slice(pki.client.cert.as_bytes())
                .unwrap()
                .to_vec(),
        }
    }

    #[test]
    fn changes_need_an_admins_signature_over_the_plan() {
        let pki = pki();
        let host = fake(&pki);
        let cfg = Config::from_yaml(MIRROR).unwrap();
        let plan = host.plan(&cfg).unwrap();
        assert!(plan.needs_approval());

        let err = host.apply(&cfg, None, "test").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition);
        let mut forged = approve(&pki, &plan);
        forged.signature[0] ^= 1;
        let err = host.apply(&cfg, Some(&forged), "test").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Denied);

        let other = Config::from_yaml(&MIRROR.replace("FAKE0001", "FAKE0002")).unwrap();
        let err = host
            .apply(&other, Some(&approve(&pki, &plan)), "test")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition, "{err}");

        let done = host
            .apply(&cfg, Some(&approve(&pki, &plan)), "test")
            .unwrap();
        assert_eq!(done.steps_run, 1);
        assert_eq!(done.plan, plan);
        let noop = host.plan(&cfg).unwrap();
        assert!(noop.is_noop());
        host.apply(&cfg, None, "test").unwrap();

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
