//! Everything that needs privileges on the host, behind one interface.
//!
//! [`Local`] reads disks and drives ZFS directly. The `nook-helper` daemon runs
//! it as root and [`serve`]s it on a Unix socket; the network-facing `nookd`
//! runs unprivileged and talks to it through [`Remote`]. Only fixed operations
//! cross the socket: an apply is re-observed and re-planned inside the helper,
//! and runs only with an admin's signature over those exact steps, so the
//! caller can neither run arbitrary commands nor approve changes itself.

pub mod devices;
pub mod lights;
pub mod metrics;
pub mod os;
mod provision;
pub mod replicate;
pub mod scrub;
pub mod smart;
pub mod snapshots;
#[cfg(unix)]
mod socket;
pub mod toolbox;
pub mod workloads;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use nook_config::{
    Config, IscsiSecret, NvmeKey, Password, Provisioner, Pull, Replication, TOOLBOX_MAX,
    ToolboxSession,
};
use nook_disks::fake::FakeInventory;
use nook_disks::{Disk, Inventory, Usage};
use nook_pki::approval::{
    Approval, Change, Refused, Verifier, change_digest, iscsi_secret_digest, nvme_key_digest,
    password_digest, reboot_digest, toolbox_digest, unlock_digest, upgrade_digest, workload_digest,
};
use nook_plan::{ApplyError, FakeSystem, LocalSystem, Plan, System};
use nook_zfs::fake::FakeZfs;
use nook_zfs::{Importable, Pool, Snapshot, Zfs};
use serde::{Deserialize, Serialize};

pub use provision::{Provisioned, Provisioning};
#[cfg(unix)]
pub use socket::{MAX_REQUEST, Remote, serve};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long a toolbox may take to close once it was left.
const TOOLBOX_CLOSES: Duration = Duration::from_secs(2);

/// This host's name, as approvals name it.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "nook".into())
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
    /// What that pool calls this disk's devices.
    pub member_devices: Vec<String>,
    /// What it is used for outside of pools.
    pub usage: Usage,
    /// The drive bay it is in, if the host can tell.
    #[serde(default)]
    pub bay: Option<BayInfo>,
    /// The latest SMART reading, if the disk has been read.
    #[serde(default)]
    pub smart: Option<smart::Health>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BayInfo {
    /// Empty for NVMe, whose slots are the host's own.
    pub enclosure: String,
    pub slot: String,
}

impl From<nook_disks::Bay> for BayInfo {
    fn from(b: nook_disks::Bay) -> Self {
        Self {
            enclosure: b.enclosure,
            slot: b.slot,
        }
    }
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
    /// The drive bays their enclosure says nothing is in.
    fn empty_bays(&self) -> Result<Vec<BayInfo>, HostError>;
    /// The devices a workload can be given.
    fn devices(&self) -> Result<Vec<devices::DeviceInfo>, HostError>;
    /// Turn the locate light of a disk's bay on or off. `disk` is its kernel
    /// name, serial or WWN.
    fn locate(&self, disk: &str, on: bool) -> Result<(), HostError>;
    fn pools(&self) -> Result<PoolsInfo, HostError>;
    /// The snapshots of `dataset`, not its children's, or of every pool.
    fn snapshots(&self, dataset: Option<&str>) -> Result<Vec<Snapshot>, HostError>;
    /// What the snapshot policies did lately.
    fn snapshot_report(&self) -> Result<snapshots::Report, HostError>;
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
    /// The running image version, what is installed and what is offered.
    fn updates(&self, check: bool) -> Result<Updates, HostError>;
    /// Start installing image `version` into the inactive slot, with an admin's
    /// approval of exactly that for this boot.
    fn upgrade(
        &self,
        version: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// Reboot, with an admin's approval for this boot. With `maintenance`, into
    /// maintenance mode, which lasts until the reboot after that.
    fn reboot(
        &self,
        maintenance: bool,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// What the toolbox is doing.
    fn toolbox(&self) -> Result<toolbox::State, HostError>;
    /// Open a toolbox, root on the host, from `image` for `seconds`, for the
    /// admin whose approval for this boot this is.
    fn open_toolbox(
        &self,
        image: &str,
        seconds: u64,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// The workloads last applied, and what each is doing.
    fn workloads(&self) -> Result<WorkloadList, HostError>;
    /// Start, stop or restart a workload, with an admin's approval for this boot.
    fn act_on_workload(
        &self,
        name: &str,
        action: Action,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// The plan to undo a workload's last update.
    fn plan_rollback(&self, name: &str) -> Result<Plan, HostError>;
    /// Plan that again and run it, with an admin's signature over its steps.
    fn roll_back(
        &self,
        name: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError>;
    /// Whose SMB passwords are set, but never the passwords.
    fn passwords(&self) -> Result<PasswordList, HostError>;
    /// Set the SMB password of the user `name` to the one with the NT hash
    /// `nt_hash`, in hex, or remove it if that is empty. Needs an admin's
    /// approval for this boot.
    fn set_password(
        &self,
        name: &str,
        nt_hash: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// Load the key of an encrypted dataset until the next reboot, and mount what
    /// that unlocks. Needs an admin's approval for this boot.
    fn unlock(
        &self,
        dataset: &str,
        key: &[u8],
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// The volumes offered over NVMe/TCP, and which hosts have a key, but never
    /// the keys.
    fn nvme_shares(&self) -> Result<NvmeShares, HostError>;
    /// Set the key that the machine `name` uses volumes with, or remove it if
    /// `key` is empty, with an admin's approval of exactly that for this boot.
    fn set_nvme_key(
        &self,
        name: &str,
        key: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// The volumes offered over iSCSI, and which machines have a secret, but
    /// never the secrets.
    fn iscsi_shares(&self) -> Result<IscsiShares, HostError>;
    /// Set the secret that the machine `name` uses volumes with, or remove it if
    /// `secret` is empty, with an admin's approval of exactly that for this boot.
    fn set_iscsi_secret(
        &self,
        name: &str,
        secret: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// The volumes that the provisioner `who` made, or only `name`.
    fn provisioned(&self, who: &str, name: Option<&str>) -> Result<Provisioning, HostError>;
    /// Change a volume of the provisioner that signed `change`, for this boot.
    fn change_provisioned(
        &self,
        change: &Change,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError>;
    /// A workload's last `lines` log lines, or the first that many after the
    /// line with the cursor `after`.
    fn workload_logs(
        &self,
        name: &str,
        after: Option<&str>,
        lines: u32,
    ) -> Result<Vec<LogLine>, HostError>;
    /// What the host named `reader` in its certificate may fetch.
    fn offers(&self, reader: &str) -> Result<Vec<Offer>, HostError>;
    /// Write a part of `dataset` to `out`, if `reader` may have it. What was
    /// written before an error can be received and resumed.
    fn send_snapshot(
        &self,
        reader: &str,
        dataset: &str,
        part: &Part,
        out: &mut dyn Write,
    ) -> Result<(), HostError>;
    /// What this host fetches.
    fn pulls(&self) -> Result<Vec<Pull>, HostError>;
    /// The copies that come of that.
    fn copies(&self) -> Result<Vec<Copy>, HostError>;
    /// Receive a stream as `snapshot` of the copy that `pull` keeps of `dataset`.
    fn receive_snapshot(
        &self,
        pull: &str,
        dataset: &str,
        snapshot: &str,
        input: &mut dyn Read,
    ) -> Result<(), HostError>;
    /// Drop what an interrupted receive left of that copy's next snapshot.
    fn abandon_copy(&self, pull: &str, dataset: &str) -> Result<(), HostError>;
}

/// A passphrase is the longest key ZFS takes, at 512 bytes and a line's end.
const MAX_KEY: usize = 514;

/// What is offered over NVMe/TCP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeShares {
    /// The running boot, which approvals to set a key name.
    pub boot_id: String,
    pub shares: Vec<NvmeShareInfo>,
    pub provisioners: Vec<NvmeProvisioner>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeShareInfo {
    pub nqn: String,
    pub volume: String,
    /// Whether it can be connected to: its volume is there, and one of its
    /// hosts has a key.
    pub offered: bool,
    /// Who may connect, and when their key was set, in Unix seconds; 0 if they
    /// have none.
    pub hosts: Vec<(String, u64)>,
}

/// The machines that a provisioner may offer its volumes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NvmeProvisioner {
    pub name: String,
    pub hosts: Vec<(String, u64)>,
}

/// What is offered over iSCSI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IscsiShares {
    /// The running boot, which approvals to set a secret name.
    pub boot_id: String,
    pub shares: Vec<IscsiShareInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IscsiShareInfo {
    pub iqn: String,
    pub volume: String,
    /// Whether it can be connected to: its volume is there, and one of its
    /// initiators has a secret.
    pub offered: bool,
    /// Who may connect, and when their secret was set, in Unix seconds; 0 if
    /// they have none.
    pub initiators: Vec<(String, u64)>,
}

pub use os::{Updates, Upgrade, UpgradeState};
pub use replicate::{Copy, Next, Offer, Part, Partial};
use workloads::State;
pub use workloads::{Action, LogLine, PasswordList, WorkloadInfo, WorkloadList};

/// The host itself, or fakes of it.
pub struct Local {
    inv: Arc<dyn Inventory>,
    zfs: Arc<dyn Zfs>,
    sys: Arc<dyn System>,
    os: Arc<dyn os::Os>,
    workloads: Arc<dyn workloads::Workloads>,
    toolbox: Arc<dyn toolbox::Toolbox>,
    /// Where sysupdate puts each version's list of supported ZFS pool features.
    zfs_features: PathBuf,
    approvals: Verifier,
    /// SMART readings, refreshed elsewhere; none with the fake backend.
    smart: Option<Arc<smart::Smart>>,
    snapshots: Mutex<snapshots::Report>,
    /// The host booted into maintenance mode.
    maintenance: bool,
    /// Where the devices and what the kernel says of them are.
    root: PathBuf,
    /// Serializes plan and apply so an apply always acts on the state it observed.
    lock: Mutex<()>,
}

impl Local {
    pub fn new(inv: Arc<dyn Inventory>, zfs: Arc<dyn Zfs>, approvals: Verifier) -> Self {
        Self {
            inv,
            zfs,
            sys: Arc::new(LocalSystem::new("/")),
            os: Arc::new(os::Systemd::default()),
            workloads: Arc::new(workloads::Systemd::default()),
            toolbox: Arc::new(toolbox::Systemd::default()),
            zfs_features: PathBuf::from("/var/lib/nook-zfs-features"),
            approvals,
            smart: None,
            snapshots: Mutex::default(),
            maintenance: false,
            root: "/".into(),
            lock: Mutex::new(()),
        }
    }

    pub fn with_smart(mut self, smart: Arc<smart::Smart>) -> Self {
        self.smart = Some(smart);
        self
    }

    /// Change nothing but the OS version: no pool is imported.
    pub fn with_maintenance(mut self, on: bool) -> Self {
        self.maintenance = on;
        self
    }

    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    pub fn with_os(mut self, os: Arc<dyn os::Os>) -> Self {
        self.os = os;
        self
    }

    pub fn with_workloads(mut self, workloads: Arc<dyn workloads::Workloads>) -> Self {
        self.workloads = workloads;
        self
    }

    pub fn with_toolbox(mut self, toolbox: Arc<dyn toolbox::Toolbox>) -> Self {
        self.toolbox = toolbox;
        self
    }

    pub fn with_system(mut self, sys: Arc<dyn System>) -> Self {
        self.sys = sys;
        self
    }

    pub fn with_zfs_features(mut self, dir: impl Into<PathBuf>) -> Self {
        self.zfs_features = dir.into();
        self
    }

    /// The features `version`'s OpenZFS lacks but an imported pool has enabled,
    /// as "pool tank: a, b"; empty if it can read them all or published no list.
    fn unreadable_features(&self, version: &str) -> Result<Vec<String>, HostError> {
        let path = self
            .zfs_features
            .join(format!("nook_{version}.zfs-features"));
        let list = match std::fs::read_to_string(&path) {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(%version, "no list of supported ZFS features; not checking");
                return Ok(Vec::new());
            }
            Err(e) => return Err(unavailable(format!("{}: {e}", path.display()))),
        };
        let supported: BTreeSet<&str> = list
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let mut out = Vec::new();
        for pool in self.zfs.pools().map_err(unavailable)? {
            let missing: Vec<String> = self
                .zfs
                .features(&pool.name)
                .map_err(unavailable)?
                .into_iter()
                .filter(|f| !supported.contains(f.as_str()))
                .collect();
            if !missing.is_empty() {
                out.push(format!("pool {}: {}", pool.name, missing.join(", ")));
            }
        }
        Ok(out)
    }

    /// Four blank 4 TiB disks sda..sdd (serials FAKE0000..FAKE0003), no pools,
    /// and image 0.1.0 running with 0.2.0 offered.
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
        .with_os(Arc::new(os::FakeOs::new("0.1.0", Some("0.2.0"))))
        .with_system(Arc::new(FakeSystem::new("nas")))
        .with_workloads(Arc::new(workloads::FakeWorkloads::default()))
        .with_toolbox(Arc::new(toolbox::FakeToolbox::default()))
        .with_root("/nonexistent")
    }

    /// Follow the snapshot policies last applied, and keep what came of it for
    /// [`Host::snapshot_report`].
    pub fn run_snapshot_policies(&self, now: u64) {
        let run = match self.sys.snapshot_retention() {
            Ok(keep) => snapshots::run(self.zfs.as_ref(), &keep, now),
            Err(e) => {
                let mut none = snapshots::Outcome::default();
                none.fail(snapshots::ALL, format!("read the policies: {e}"));
                none
            }
        };
        self.report().record(run, now);
    }

    fn replication(&self) -> Result<Replication, HostError> {
        self.sys.replication().map_err(unavailable)
    }

    fn report(&self) -> std::sync::MutexGuard<'_, snapshots::Report> {
        self.snapshots.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Check `approval` covers `digest`, for an action described as `what`.
    fn approve(
        &self,
        what: &str,
        digest: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<String, HostError> {
        let a = approval.ok_or_else(|| {
            HostError::new(
                ErrorKind::Precondition,
                format!("{what} needs an admin's signed approval"),
            )
        })?;
        self.approvals
            .verify(a, digest, SystemTime::now())
            .map_err(|e| refused_approval(e, what, caller))
    }

    fn volumes_of<'a>(&'a self, who: &'a Provisioner) -> provision::Volumes<'a> {
        provision::Volumes {
            zfs: self.zfs.as_ref(),
            sys: self.sys.as_ref(),
            who,
        }
    }

    /// Only names that were applied reach systemd or the journal.
    fn applied_workload(&self, name: &str) -> Result<(), HostError> {
        let found = self
            .sys
            .workloads()
            .map_err(unavailable)?
            .iter()
            .any(|d| d.workload.name == name);
        found.then_some(()).ok_or_else(|| {
            HostError::new(ErrorKind::Invalid, format!("there is no workload {name:?}"))
        })
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        // The guarded state is the host, not anything in memory, so a panic
        // while holding the lock leaves nothing to repair.
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// [`Self::guard`], for what needs the pools.
    fn guard_pools(&self) -> Result<std::sync::MutexGuard<'_, ()>, HostError> {
        self.has_pools()?;
        Ok(self.guard())
    }

    fn has_pools(&self) -> Result<(), HostError> {
        if self.maintenance {
            return Err(HostError::new(ErrorKind::Precondition, os::IN_MAINTENANCE));
        }
        Ok(())
    }

    fn plan_locked(&self, cfg: &Config) -> Result<Plan, HostError> {
        let obs = nook_plan::observe(cfg, self.inv.as_ref(), self.zfs.as_ref(), self.sys.as_ref())
            .map_err(|e| HostError::new(ErrorKind::Unavailable, format!("observe host: {e}")))?;
        Ok(nook_plan::plan(cfg, &obs))
    }

    fn plan_rollback_locked(&self, name: &str) -> Result<Plan, HostError> {
        self.applied_workload(name)?;
        nook_plan::plan_rollback(name, self.zfs.as_ref(), self.sys.as_ref()).map_err(unavailable)
    }

    /// Run a plan just made, if `approval` is an admin's signature over it.
    fn run_plan(
        &self,
        plan: Plan,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError> {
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
        match nook_plan::apply(
            &plan,
            Some(&plan.hash),
            self.inv.as_ref(),
            self.zfs.as_ref(),
            self.sys.as_ref(),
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
}

fn refused_approval(e: Refused, what: &str, caller: &str) -> HostError {
    tracing::warn!(%caller, action = what, error = %e, "approval refused");
    let kind = match e {
        Refused::Expired | Refused::TooLong | Refused::Stale => ErrorKind::Precondition,
        _ => ErrorKind::Denied,
    };
    HostError::new(kind, e)
}

fn unavailable(e: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorKind::Unavailable, e)
}

impl Host for Local {
    fn disks(&self) -> Result<Vec<DiskInfo>, HostError> {
        let readings = self
            .smart
            .as_ref()
            .map(|s| s.readings())
            .unwrap_or_default();
        let pools = self.zfs.pools().map_err(unavailable)?;
        let mut members = BTreeMap::new();
        let mut devices: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for p in &pools {
            for path in p.status.device_paths() {
                if let Some(d) = self.inv.disk_for_path(Path::new(path)) {
                    devices.entry(d.clone()).or_default().push(path.into());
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
                member_devices: devices.remove(&disk.name).unwrap_or_default(),
                usage: self.inv.usage(&disk.name),
                bay: self.inv.bay(&disk.name).map(BayInfo::from),
                smart: readings.get(&disk.name).map(smart::Health::from),
                disk,
            })
            .collect())
    }

    fn empty_bays(&self) -> Result<Vec<BayInfo>, HostError> {
        Ok(self
            .inv
            .empty_bays()
            .into_iter()
            .map(BayInfo::from)
            .collect())
    }

    fn devices(&self) -> Result<Vec<devices::DeviceInfo>, HostError> {
        let mut found = devices::list(&self.root);
        for w in self.sys.workloads().map_err(unavailable)? {
            for d in &w.workload.devices {
                if let Some(d) = found.iter_mut().find(|f| f.path == d.device) {
                    d.workloads.push(w.workload.name.clone());
                }
            }
        }
        Ok(found)
    }

    fn locate(&self, disk: &str, on: bool) -> Result<(), HostError> {
        let invalid = |m: String| HostError::new(ErrorKind::Invalid, m);
        let found: Vec<Disk> = self
            .inv
            .disks()
            .map_err(unavailable)?
            .into_iter()
            .filter(|d| d.name == disk || d.matches_serial(disk) || d.matches_wwn(disk))
            .collect();
        let [d] = &found[..] else {
            return Err(invalid(if found.is_empty() {
                format!("no disk {disk} is attached")
            } else {
                format!("{disk} matches more than one disk; use a kernel name or WWN")
            }));
        };
        let light = self
            .inv
            .bay(&d.name)
            .and_then(|b| b.locate)
            .ok_or_else(|| invalid(format!("the bay of {} has no locate light", d.name)))?;
        nook_disks::set_light(&light, on).map_err(unavailable)
    }

    fn pools(&self) -> Result<PoolsInfo, HostError> {
        Ok(PoolsInfo {
            pools: self.zfs.pools().map_err(unavailable)?,
            importable: self.zfs.importable().map_err(unavailable)?,
        })
    }

    fn snapshots(&self, dataset: Option<&str>) -> Result<Vec<Snapshot>, HostError> {
        let Some(dataset) = dataset else {
            return self.zfs.all_snapshots().map_err(unavailable);
        };
        let invalid = |e: String| HostError::new(ErrorKind::Invalid, e);
        nook_config::valid_dataset_name(dataset).map_err(invalid)?;
        self.zfs.snapshots(dataset).map_err(|e| match e {
            nook_zfs::Error::NotFound(e) => invalid(e),
            e => unavailable(e),
        })
    }

    fn snapshot_report(&self) -> Result<snapshots::Report, HostError> {
        Ok(self.report().clone())
    }

    fn plan(&self, cfg: &Config) -> Result<Plan, HostError> {
        let _guard = self.guard_pools()?;
        self.plan_locked(cfg)
    }

    fn apply(
        &self,
        cfg: &Config,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError> {
        let _guard = self.guard_pools()?;
        let applied = self.run_plan(self.plan_locked(cfg)?, approval, caller)?;
        // A volume can have grown while telling those who use it failed. Only
        // then: a refresh drops any share whose device is missing just now.
        let failed = |e| {
            unavailable(format!(
                "applied, but NVMe hosts may not see it yet: {e}; apply again"
            ))
        };
        if self.sys.nvme_refresh_owed().map_err(failed)? {
            self.sys.refresh_nvme().map_err(failed)?;
        }
        Ok(applied)
    }

    fn metrics(&self) -> Result<String, HostError> {
        let smart = self
            .smart
            .as_ref()
            .map(|s| s.readings())
            .unwrap_or_default();
        let workloads = self
            .workloads()
            .inspect_err(|e| tracing::warn!("metrics: list workloads: {}", e.message))
            .ok();
        // Not inside the call: it would hold up the policies while zfs answers.
        let snapshots_failing = self.report().failing.len();
        let copies = self
            .replication()
            .and_then(|r| Ok((r.pull, self.copies()?)))
            .inspect_err(|e| tracing::warn!("metrics: list copies: {}", e.message))
            .unwrap_or_default();
        let shares = self
            .nvme_shares()
            .inspect_err(|e| tracing::warn!("metrics: list NVMe shares: {}", e.message))
            .map(|s| s.shares)
            .unwrap_or_default();
        let iscsi = self
            .iscsi_shares()
            .inspect_err(|e| tracing::warn!("metrics: list iSCSI shares: {}", e.message))
            .map(|s| s.shares)
            .unwrap_or_default();
        Ok(metrics::render(
            self.inv.as_ref(),
            self.zfs.as_ref(),
            &smart,
            workloads.as_ref().map(|l| l.workloads.as_slice()),
            snapshots_failing,
            VERSION,
        ) + &metrics::replication(&copies.0, &copies.1)
            + &metrics::nvme(&shares)
            + &metrics::iscsi(&iscsi))
    }

    fn updates(&self, check: bool) -> Result<Updates, HostError> {
        self.os.updates(check).map_err(unavailable)
    }

    fn upgrade(
        &self,
        version: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        if !os::valid_version(version) {
            return Err(HostError::new(
                ErrorKind::Invalid,
                format!("not a version: {version:?}"),
            ));
        }
        let _guard = self.guard();
        let u = self.os.updates(false).map_err(unavailable)?;
        if u.installed.iter().any(|v| v == version) {
            return Err(HostError::new(
                ErrorKind::Precondition,
                format!("{version} is already installed"),
            ));
        }
        if matches!(&u.upgrade, Some(up) if up.state == UpgradeState::Running) {
            return Err(HostError::new(
                ErrorKind::Precondition,
                "an upgrade is already running",
            ));
        }
        let signer = self.approve(
            &format!("upgrading to {version}"),
            &upgrade_digest(version, &u.boot_id),
            approval,
            caller,
        )?;
        self.os.start_upgrade(version).map_err(unavailable)?;
        tracing::info!(%caller, %signer, from = %u.running, to = %version, "upgrade started");
        Ok(())
    }

    fn reboot(
        &self,
        maintenance: bool,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        let _guard = self.guard();
        let u = self.os.updates(false).map_err(unavailable)?;
        let digest = reboot_digest(maintenance, &u.boot_id);
        let signer = self.approve("rebooting", &digest, approval, caller)?;
        if maintenance {
            tracing::info!(%caller, %signer, "rebooting into maintenance mode");
            return self.os.reboot_to_maintenance().map_err(unavailable);
        }
        let next = u
            .installed
            .iter()
            .max_by(|a, b| os::compare_versions(a, b))
            .filter(|v| **v != u.running);
        if let Some(next) = next {
            let unreadable = self.unreadable_features(next)?;
            if !unreadable.is_empty() {
                self.os.mark_bad(next).map_err(unavailable)?;
                let _ = std::fs::remove_file(
                    self.zfs_features.join(format!("nook_{next}.zfs-features")),
                );
                tracing::warn!(%caller, version = %next, features = %unreadable.join("; "), "marked bad: its ZFS can't read the pools");
                return Err(HostError::new(
                    ErrorKind::Precondition,
                    format!(
                        "not rebooting: {next}'s OpenZFS can't read features these pools have enabled ({}). {next} is marked bad, so the host will keep booting {}",
                        unreadable.join("; "),
                        u.running
                    ),
                ));
            }
        }
        tracing::info!(%caller, %signer, "rebooting");
        self.os.reboot().map_err(unavailable)
    }

    fn toolbox(&self) -> Result<toolbox::State, HostError> {
        self.toolbox.state().map_err(unavailable)
    }

    fn open_toolbox(
        &self,
        image: &str,
        seconds: u64,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        let wanted =
            nook_config::toolbox_image(image).map_err(|e| HostError::new(ErrorKind::Invalid, e))?;
        if !(1..=TOOLBOX_MAX.as_secs()).contains(&seconds) {
            return Err(HostError::new(
                ErrorKind::Invalid,
                format!(
                    "a toolbox can be open for at most {} hours",
                    TOOLBOX_MAX.as_secs() / 3600
                ),
            ));
        }
        let boot_id = self.os.updates(false).map_err(unavailable)?.boot_id;
        let digest = toolbox_digest(image, seconds, &boot_id);
        let signer = self.approve("opening a toolbox", &digest, approval, caller)?;
        let _guard = self.guard();
        let open = || Ok(self.toolbox.state().map_err(unavailable)? == toolbox::State::Open);
        // One that was just left may still be closing.
        let deadline = Instant::now() + TOOLBOX_CLOSES;
        while open()? {
            if Instant::now() > deadline {
                return Err(HostError::new(
                    ErrorKind::Precondition,
                    "a toolbox is open already, and there can be only one",
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        tracing::warn!(%caller, %signer, %image, seconds, "opening a toolbox");
        let session = ToolboxSession {
            client: hex::encode(approval.map_or(&[][..], |a| &a.cert)),
            seconds,
        };
        self.toolbox.open(&wanted, &session).map_err(unavailable)
    }

    fn workloads(&self) -> Result<WorkloadList, HostError> {
        let workloads = self
            .sys
            .workloads()
            .map_err(unavailable)?
            .into_iter()
            .map(|d| {
                let mut status = self
                    .workloads
                    .status(&d.workload.name)
                    .map_err(unavailable)?;
                let attached = |d: &nook_config::Device| {
                    self.root.join(d.device.trim_start_matches('/')).exists()
                };
                if matches!(
                    status.state,
                    State::Stopped | State::Retrying | State::Failed
                ) && !d.workload.devices.iter().all(attached)
                {
                    status.state = State::NoDevice;
                }
                Ok(WorkloadInfo {
                    status,
                    name: d.workload.name,
                    image: d.workload.image,
                    digest: d.digest.to_string(),
                })
            })
            .collect::<Result<_, HostError>>()?;
        Ok(WorkloadList {
            boot_id: self.workloads.boot_id().map_err(unavailable)?,
            workloads,
        })
    }

    fn act_on_workload(
        &self,
        name: &str,
        action: Action,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        let _guard = self.guard_pools()?;
        self.applied_workload(name)?;
        let boot_id = self.workloads.boot_id().map_err(unavailable)?;
        let verb = action.verb();
        let signer = self.approve(
            &format!("a workload's {verb}"),
            &workload_digest(verb, name, &boot_id),
            approval,
            caller,
        )?;
        self.workloads.act(name, action).map_err(unavailable)?;
        tracing::info!(%caller, %signer, workload = %name, "{verb}");
        Ok(())
    }

    fn plan_rollback(&self, name: &str) -> Result<Plan, HostError> {
        let _guard = self.guard_pools()?;
        self.plan_rollback_locked(name)
    }

    fn roll_back(
        &self,
        name: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError> {
        let _guard = self.guard_pools()?;
        self.run_plan(self.plan_rollback_locked(name)?, approval, caller)
    }

    fn passwords(&self) -> Result<PasswordList, HostError> {
        let set = self.sys.passwords().map_err(unavailable)?;
        Ok(PasswordList {
            boot_id: self.workloads.boot_id().map_err(unavailable)?,
            set: set.into_iter().map(|(n, p)| (n, p.set_at)).collect(),
        })
    }

    fn set_password(
        &self,
        name: &str,
        nt_hash: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
        let is_hash = nt_hash.len() == 32 && nt_hash.bytes().all(hex);
        if !nook_config::valid_account_name(name) || !(nt_hash.is_empty() || is_hash) {
            return Err(HostError::new(
                ErrorKind::Invalid,
                "not a user name and an NT hash",
            ));
        }
        let _guard = self.guard_pools()?;
        let boot_id = self.workloads.boot_id().map_err(unavailable)?;
        let signer = self.approve(
            "setting a password",
            &password_digest(name, nt_hash, &boot_id),
            approval,
            caller,
        )?;
        let mut all = self.sys.passwords().map_err(unavailable)?;
        if nt_hash.is_empty() {
            all.remove(name);
        } else {
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            let password = Password {
                nt_hash: nt_hash.into(),
                set_at: now.unwrap_or_default().as_secs(),
            };
            all.insert(name.into(), password);
        }
        self.sys.set_passwords(&all).map_err(unavailable)?;
        tracing::info!(%caller, %signer, user = %name, removed = nt_hash.is_empty(), "password changed");
        for d in self.sys.workloads().map_err(unavailable)? {
            let w = &d.workload;
            if w.reads_passwords() && w.users.iter().any(|u| u == name) {
                self.workloads.reload_passwords(&w.name).map_err(|e| {
                    unavailable(format!(
                        "the password is saved, but workload {} still has the old one: {e}",
                        w.name
                    ))
                })?;
            }
        }
        Ok(())
    }

    fn unlock(
        &self,
        dataset: &str,
        key: &[u8],
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        nook_config::valid_dataset_name(dataset)
            .map_err(|e| HostError::new(ErrorKind::Invalid, e))?;
        if key.is_empty() || key.len() > MAX_KEY {
            return Err(HostError::new(ErrorKind::Invalid, "not a key"));
        }
        let _guard = self.guard_pools()?;
        let boot_id = self.workloads.boot_id().map_err(unavailable)?;
        let signer = self.approve(
            "unlocking a dataset",
            &unlock_digest(dataset, &boot_id),
            approval,
            caller,
        )?;
        self.zfs.load_key(dataset, key).map_err(|e| match e {
            nook_zfs::Error::Command { stderr, .. } => {
                HostError::new(ErrorKind::Precondition, stderr)
            }
            e => unavailable(e),
        })?;
        tracing::info!(%caller, %signer, %dataset, "unlocked");
        let pool = dataset.split('/').next().unwrap_or(dataset);
        self.zfs.mount(pool).map_err(|e| {
            unavailable(format!(
                "{dataset} is unlocked, but not everything in {pool} could be mounted: {e}"
            ))
        })?;
        let nvme = self.sys.refresh_nvme();
        nvme.and(self.sys.refresh_iscsi()).map_err(|e| {
            unavailable(format!(
                "{dataset} is unlocked, but its volumes aren't offered again: {e}"
            ))
        })
    }

    fn nvme_shares(&self) -> Result<NvmeShares, HostError> {
        let keys = self.sys.nvme_keys().map_err(unavailable)?;
        let offered = self.sys.nvme_offered().map_err(unavailable)?;
        let set_at = |h: &String| keys.get(h).map_or(0, |k| k.set_at);
        Ok(NvmeShares {
            boot_id: self.workloads.boot_id().map_err(unavailable)?,
            provisioners: (self.sys.provisioners().map_err(unavailable)?.into_iter())
                .filter(|p| !p.hosts.is_empty())
                .map(|p| NvmeProvisioner {
                    hosts: p
                        .hosts
                        .into_iter()
                        .map(|h| (h.clone(), set_at(&h)))
                        .collect(),
                    name: p.name,
                })
                .collect(),
            shares: (self.sys.nvme_devices().map_err(unavailable)?.into_iter())
                .chain(self.sys.nvme_published().map_err(unavailable)?)
                .map(|d| NvmeShareInfo {
                    offered: offered.contains(&d.target.nqn),
                    hosts: (d.target.hosts.iter())
                        .map(|h| (h.clone(), set_at(h)))
                        .collect(),
                    nqn: d.target.nqn,
                    volume: d.target.volume,
                })
                .collect(),
        })
    }

    fn provisioned(&self, who: &str, name: Option<&str>) -> Result<Provisioning, HostError> {
        let _guard = self.guard_pools()?;
        let who = provision::provisioner(self.sys.as_ref(), who)?;
        let (volumes, available) = self.volumes_of(&who).list(name)?;
        Ok(Provisioning {
            boot_id: self.workloads.boot_id().map_err(unavailable)?,
            hostname: self.approvals.host(),
            parent: who.parent,
            available,
            volumes,
        })
    }

    fn change_provisioned(
        &self,
        change: &Change,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        const WHAT: &str = "changing a provisioned volume";
        let _guard = self.guard_pools()?;
        let boot_id = self.workloads.boot_id().map_err(unavailable)?;
        let a = approval.ok_or_else(|| {
            HostError::new(
                ErrorKind::Precondition,
                format!("{WHAT} needs the provisioner's signature"),
            )
        })?;
        let who = (self.approvals)
            .verify_provisioner(a, &change_digest(change, &boot_id), SystemTime::now())
            .map_err(|e| refused_approval(e, WHAT, caller))?;
        let who = provision::provisioner(self.sys.as_ref(), &who)?;
        self.volumes_of(&who).change(change)?;
        tracing::info!(%caller, provisioner = %who.name, ?change, "provisioned volume changed");
        Ok(())
    }

    fn set_nvme_key(
        &self,
        name: &str,
        key: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        let valid = key.is_empty() || nook_config::valid_nvme_key(key);
        if !nook_config::valid_host_nqn(name) || !valid {
            return Err(HostError::new(
                ErrorKind::Invalid,
                "not a machine's NQN and a key with 32 bytes",
            ));
        }
        let _guard = self.guard_pools()?;
        let boot_id = self.workloads.boot_id().map_err(unavailable)?;
        let signer = self.approve(
            "setting a key",
            &nvme_key_digest(name, key, &boot_id),
            approval,
            caller,
        )?;
        let shares = self.sys.nvme_devices().map_err(unavailable)?;
        let provisioners = self.sys.provisioners().map_err(unavailable)?;
        let known = (shares.iter().flat_map(|d| &d.target.hosts))
            .chain(provisioners.iter().flat_map(|p| &p.hosts))
            .any(|h| h == name);
        if !key.is_empty() && !known {
            return Err(HostError::new(
                ErrorKind::Invalid,
                format!("the config shares no volume with {name}"),
            ));
        }
        let mut keys = self.sys.nvme_keys().map_err(unavailable)?;
        if key.is_empty() {
            keys.remove(name);
        } else {
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            let key = NvmeKey {
                key: key.into(),
                set_at: now.unwrap_or_default().as_secs(),
            };
            keys.insert(name.into(), key);
        }
        self.sys.set_nvme_keys(&keys).map_err(unavailable)?;
        tracing::info!(%caller, %signer, host = %name, removed = key.is_empty(), "NVMe key changed");
        self.sys
            .refresh_nvme()
            .map_err(|e| unavailable(format!("the key is saved, but not in use yet: {e}")))
    }

    fn iscsi_shares(&self) -> Result<IscsiShares, HostError> {
        let secrets = self.sys.iscsi_secrets().map_err(unavailable)?;
        let offered = self.sys.iscsi_offered().map_err(unavailable)?;
        Ok(IscsiShares {
            boot_id: self.workloads.boot_id().map_err(unavailable)?,
            shares: (self.sys.iscsi_devices().map_err(unavailable)?.into_iter())
                .map(|d| IscsiShareInfo {
                    offered: offered.contains(&d.target.iqn),
                    initiators: (d.target.initiators.into_iter())
                        .map(|i| {
                            let set_at = secrets.get(&i).map_or(0, |s| s.set_at);
                            (i, set_at)
                        })
                        .collect(),
                    iqn: d.target.iqn,
                    volume: d.target.volume,
                })
                .collect(),
        })
    }

    fn set_iscsi_secret(
        &self,
        name: &str,
        secret: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        let valid = secret.is_empty() || nook_config::valid_iscsi_secret(secret);
        if !nook_config::valid_initiator(name) || !valid {
            return Err(HostError::new(
                ErrorKind::Invalid,
                "not a machine's IQN and a secret with 16 letters, digits, - and _",
            ));
        }
        let _guard = self.guard_pools()?;
        let boot_id = self.workloads.boot_id().map_err(unavailable)?;
        let signer = self.approve(
            "setting a secret",
            &iscsi_secret_digest(name, secret, &boot_id),
            approval,
            caller,
        )?;
        let shares = self.sys.iscsi_devices().map_err(unavailable)?;
        let known = (shares.iter()).any(|d| d.target.initiators.iter().any(|i| i == name));
        if !secret.is_empty() && !known {
            return Err(HostError::new(
                ErrorKind::Invalid,
                format!("the config shares no volume with {name}"),
            ));
        }
        let mut secrets = self.sys.iscsi_secrets().map_err(unavailable)?;
        if secret.is_empty() {
            secrets.remove(name);
        } else {
            let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
            let secret = IscsiSecret {
                secret: secret.into(),
                set_at: now.unwrap_or_default().as_secs(),
            };
            secrets.insert(name.into(), secret);
        }
        self.sys.set_iscsi_secrets(&secrets).map_err(unavailable)?;
        tracing::info!(%caller, %signer, initiator = %name, removed = secret.is_empty(), "iSCSI secret changed");
        self.sys
            .refresh_iscsi()
            .map_err(|e| unavailable(format!("the secret is saved, but not in use yet: {e}")))
    }

    fn workload_logs(
        &self,
        name: &str,
        after: Option<&str>,
        lines: u32,
    ) -> Result<Vec<LogLine>, HostError> {
        self.applied_workload(name)?;
        self.workloads.logs(name, after, lines).map_err(unavailable)
    }

    fn offers(&self, reader: &str) -> Result<Vec<Offer>, HostError> {
        self.has_pools()?;
        let cfg = self.replication()?;
        Ok(replicate::offers(self.zfs.as_ref(), &cfg, reader))
    }

    fn send_snapshot(
        &self,
        reader: &str,
        dataset: &str,
        part: &Part,
        out: &mut dyn Write,
    ) -> Result<(), HostError> {
        let cfg = self.replication()?;
        replicate::send(self.zfs.as_ref(), &cfg, reader, dataset, part, out)
    }

    fn pulls(&self) -> Result<Vec<Pull>, HostError> {
        Ok(self.replication()?.pull)
    }

    fn copies(&self) -> Result<Vec<Copy>, HostError> {
        replicate::copies(self.zfs.as_ref(), &self.replication()?)
    }

    fn receive_snapshot(
        &self,
        pull: &str,
        dataset: &str,
        snapshot: &str,
        input: &mut dyn Read,
    ) -> Result<(), HostError> {
        let cfg = self.replication()?;
        replicate::receive(self.zfs.as_ref(), &cfg, pull, dataset, snapshot, input)
    }

    fn abandon_copy(&self, pull: &str, dataset: &str) -> Result<(), HostError> {
        replicate::abandon(self.zfs.as_ref(), &self.replication()?, pull, dataset)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nook_pki::approval::{LIFETIME, deadline, sign};
    use nook_pki::{Bundle, generate};
    use rustls_pki_types::pem::PemObject;

    pub(crate) const MIRROR: &str = "version: v1alpha1\nstorage:\n  pools:\n    - { name: tank, mode: create, layout: mirror, disks: [ { serial: FAKE0000 }, { serial: FAKE0001 } ] }\n";

    pub(crate) fn pki() -> Bundle {
        generate(&["localhost".into()], "alice", 30, 30).unwrap()
    }

    pub(crate) fn fake(pki: &Bundle) -> Local {
        Local::fake(Verifier::new(pki.ca.cert.as_bytes(), "nas").unwrap())
    }

    pub(crate) fn tank() -> nook_zfs::CreatePool {
        nook_zfs::CreatePool {
            name: "tank".into(),
            vdev_type: None,
            devices: vec!["/dev/sda".into()],
            spares: vec![],
            properties: Default::default(),
            root_properties: Default::default(),
        }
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

    fn approve_digest(pki: &Bundle, digest: &str) -> Approval {
        let not_after = deadline(LIFETIME);
        Approval {
            digest: digest.into(),
            host: "nas".into(),
            not_after,
            signature: sign(&pki.client.key, digest, "nas", not_after).unwrap(),
            cert: rustls_pki_types::CertificateDer::from_pem_slice(pki.client.cert.as_bytes())
                .unwrap()
                .to_vec(),
        }
    }

    #[test]
    fn a_toolbox_opens_for_whoever_signed_for_it() {
        let pki = pki();
        let opened = Arc::new(toolbox::FakeToolbox::default());
        let host = fake(&pki).with_toolbox(opened.clone());
        let image = format!("quay.io/a/shell@sha256:{}", "c".repeat(64));
        let boot = host.updates(false).unwrap().boot_id;
        let ok = approve_digest(&pki, &toolbox_digest(&image, 60, &boot));

        for (image, seconds, approval, kind) in [
            (&image[..], 60, None, ErrorKind::Precondition),
            (&image, 61, Some(&ok), ErrorKind::Precondition),
            (&image, 0, Some(&ok), ErrorKind::Invalid),
            (&image, 100_000, Some(&ok), ErrorKind::Invalid),
            ("quay.io/a/shell:1", 60, Some(&ok), ErrorKind::Invalid),
        ] {
            let err = host
                .open_toolbox(image, seconds, approval, "t")
                .unwrap_err();
            assert_eq!(err.kind, kind, "{err}");
        }
        assert_eq!(host.toolbox().unwrap(), toolbox::State::Closed);

        host.open_toolbox(&image, 60, Some(&ok), "t").unwrap();
        let (_, session) = opened.opened().unwrap();
        assert_eq!(session.client, hex::encode(&ok.cert));
        let err = host.open_toolbox(&image, 60, Some(&ok), "t").unwrap_err();
        assert!(err.message.contains("open already"), "{err}");
    }

    #[test]
    fn upgrades_and_reboots_need_a_signature_for_this_boot() {
        let pki = pki();
        let host = fake(&pki);
        let u = host.updates(true).unwrap();
        assert_eq!(
            (u.running.as_str(), u.available.as_deref()),
            ("0.1.0", Some("0.2.0"))
        );

        let err = host.upgrade("0.2.0", None, "t").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition);
        let wrong = approve_digest(&pki, &upgrade_digest("0.3.0", &u.boot_id));
        assert_eq!(
            host.upgrade("0.2.0", Some(&wrong), "t").unwrap_err().kind,
            ErrorKind::Precondition
        );
        let err = host.upgrade("0.2.0 --x", None, "t").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Invalid);

        let ok = approve_digest(&pki, &upgrade_digest("0.2.0", &u.boot_id));
        host.upgrade("0.2.0", Some(&ok), "t").unwrap();
        let u = host.updates(true).unwrap();
        assert_eq!(u.upgrade.unwrap().state, UpgradeState::Done);
        let err = host.upgrade("0.2.0", Some(&ok), "t").unwrap_err();
        assert!(err.message.contains("already installed"), "{err}");

        let reboot = approve_digest(&pki, &reboot_digest(false, &u.boot_id));
        host.reboot(false, Some(&reboot), "t").unwrap();
        let after = host.updates(true).unwrap();
        assert_eq!(after.running, "0.2.0");
        // An approval names the boot it was made in, so it can't be replayed after.
        assert_eq!(
            host.reboot(false, Some(&reboot), "t").unwrap_err().kind,
            ErrorKind::Precondition
        );
    }

    #[test]
    fn passwords_are_set_with_approval_and_never_shown() {
        let pki = pki();
        let host = fake(&pki);
        let boot = host.passwords().unwrap().boot_id;
        let hash = "0123456789abcdef".repeat(2);
        let set = |name: &str, hash: &str, approval: Option<&Approval>| {
            host.set_password(name, hash, approval, "t")
                .map_err(|e| e.kind)
        };
        assert_eq!(set("alice", &hash, None), Err(ErrorKind::Precondition));
        let other = approve_digest(&pki, &password_digest("bob", &hash, &boot));
        assert_eq!(
            set("alice", &hash, Some(&other)),
            Err(ErrorKind::Precondition)
        );
        for (name, hash) in [
            ("alice", "AB"),
            ("Alice\n", &hash[..]),
            ("alice", &hash[1..]),
        ] {
            assert_eq!(
                set(name, hash, None),
                Err(ErrorKind::Invalid),
                "{name} {hash}"
            );
        }

        let ok = approve_digest(&pki, &password_digest("alice", &hash, &boot));
        set("alice", &hash, Some(&ok)).unwrap();
        let list = host.passwords().unwrap();
        assert!(list.set["alice"] > 1_700_000_000);
        assert!(!serde_json::to_string(&list).unwrap().contains(&hash));
        assert_eq!(host.sys.passwords().unwrap()["alice"].nt_hash, hash);

        let gone = approve_digest(&pki, &password_digest("alice", "", &boot));
        set("alice", "", Some(&gone)).unwrap();
        assert!(host.passwords().unwrap().set.is_empty());
    }

    #[test]
    fn a_provisioner_signs_for_its_volumes() {
        let pki = pki();
        let host = fake(&pki);
        let sign_as = |name: &str, role, c: &Change, boot: &str| {
            let cert = nook_pki::issue_client(&pki.ca.key, name, role, 30).unwrap();
            let signer = Bundle {
                client: cert,
                ..pki.clone()
            };
            approve_digest(&signer, &change_digest(c, boot))
        };
        assert_eq!(
            host.provisioned("k8s", None).unwrap_err().kind,
            ErrorKind::Denied
        );
        let who = |name: &str| Provisioner {
            name: name.into(),
            parent: format!("tank/{name}"),
            hosts: vec![],
        };
        host.sys
            .set_provisioners(&[who("k8s"), who("lab")])
            .unwrap();
        host.zfs.create_pool(&tank()).unwrap();
        for ds in ["tank/k8s", "tank/lab"] {
            host.zfs.create_dataset(ds, &Default::default()).unwrap();
        }
        let boot = host.provisioned("k8s", None).unwrap().boot_id;
        let c = Change::CreateBlock {
            name: "pvc-1".into(),
            size: 1 << 30,
            sparse: false,
        };
        let change = |a: Option<&Approval>| host.change_provisioned(&c, a, "t").map_err(|e| e.kind);
        use nook_pki::Role;
        assert_eq!(change(None), Err(ErrorKind::Precondition));
        for (name, role, boot, refused) in [
            ("k8s", Role::Admin, &boot[..], ErrorKind::Denied),
            ("nobody", Role::Provision, &boot, ErrorKind::Denied),
            ("k8s", Role::Provision, "another", ErrorKind::Precondition),
        ] {
            let a = sign_as(name, role, &c, boot);
            assert_eq!(change(Some(&a)), Err(refused), "{name}");
        }
        change(Some(&sign_as("k8s", Role::Provision, &c, &boot))).unwrap();
        assert_eq!(host.provisioned("k8s", None).unwrap().volumes.len(), 1);
        assert!(host.provisioned("lab", None).unwrap().volumes.is_empty());
    }

    #[test]
    fn nvme_keys_are_set_with_approval_for_hosts_in_the_config() {
        let pki = pki();
        let host = fake(&pki);
        let target = nook_config::NvmeTarget {
            nqn: "nqn.x:vm".into(),
            volume: "tank/vm".into(),
            hosts: vec!["nqn.one".into()],
        };
        let device = nook_config::NvmeDevice { target, guid: 1 };
        host.sys.set_nvme_devices(&[device]).unwrap();
        let boot = host.nvme_shares().unwrap().boot_id;
        let key = nook_config::nvme_key(&[7; 32]);
        let approved = |name: &str, key: &str| {
            let ok = approve_digest(&pki, &nvme_key_digest(name, key, &boot));
            host.set_nvme_key(name, key, Some(&ok), "t")
        };
        assert!(!host.nvme_shares().unwrap().shares[0].offered);
        let refused = |r: Result<(), HostError>| r.unwrap_err().kind;
        assert_eq!(
            refused(host.set_nvme_key("nqn.one", &key, None, "t")),
            ErrorKind::Precondition
        );
        let other = approve_digest(&pki, &nvme_key_digest("nqn.two", &key, &boot));
        assert_eq!(
            refused(host.set_nvme_key("nqn.one", &key, Some(&other), "t")),
            ErrorKind::Precondition
        );
        for (name, key) in [("nqn.two", &key[..]), ("nqn.one", "x"), ("one", &key)] {
            assert_eq!(refused(approved(name, key)), ErrorKind::Invalid, "{name}");
        }

        approved("nqn.one", &key).unwrap();
        let now = host.nvme_shares().unwrap();
        assert!(now.shares[0].offered && now.shares[0].hosts[0].1 > 1_700_000_000);
        assert!(!serde_json::to_string(&now).unwrap().contains(&key));
        assert!(
            host.metrics()
                .unwrap()
                .contains("nook_nvme_share_offered{volume=\"tank/vm\"} 1\n")
        );

        approved("nqn.one", "").unwrap();
        assert!(!host.nvme_shares().unwrap().shares[0].offered);
    }

    #[test]
    fn iscsi_secrets_are_set_with_approval_for_machines_in_the_config() {
        let pki = pki();
        let host = fake(&pki);
        let target = nook_config::IscsiTarget {
            iqn: "iqn.x:vm".into(),
            volume: "tank/vm".into(),
            initiators: vec!["iqn.x:one".into()],
        };
        let device = nook_config::IscsiDevice { target, guid: 1 };
        host.sys.set_iscsi_devices(&[device]).unwrap();
        let boot = host.iscsi_shares().unwrap().boot_id;
        let secret = nook_config::iscsi_secret(&[7; 12]).unwrap();
        let approved = |name: &str, secret: &str| {
            let ok = approve_digest(&pki, &iscsi_secret_digest(name, secret, &boot));
            host.set_iscsi_secret(name, secret, Some(&ok), "t")
        };
        assert!(!host.iscsi_shares().unwrap().shares[0].offered);
        let refused = |r: Result<(), HostError>| r.unwrap_err().kind;
        let other = approve_digest(&pki, &iscsi_secret_digest("iqn.x:two", &secret, &boot));
        for approval in [None, Some(&other)] {
            assert_eq!(
                refused(host.set_iscsi_secret("iqn.x:one", &secret, approval, "t")),
                ErrorKind::Precondition
            );
        }
        for (name, secret) in [
            ("iqn.x:two", &secret[..]),
            ("iqn.x:one", "short"),
            ("iqn.x:ONE", &secret),
        ] {
            assert_eq!(
                refused(approved(name, secret)),
                ErrorKind::Invalid,
                "{name}"
            );
        }

        approved("iqn.x:one", &secret).unwrap();
        let now = host.iscsi_shares().unwrap();
        assert!(now.shares[0].offered && now.shares[0].initiators[0].1 > 1_700_000_000);
        assert!(!serde_json::to_string(&now).unwrap().contains(&secret));
        assert!(
            host.metrics()
                .unwrap()
                .contains("nook_iscsi_share_offered{volume=\"tank/vm\"} 1\n")
        );

        approved("iqn.x:one", "").unwrap();
        assert!(!host.iscsi_shares().unwrap().shares[0].offered);
    }

    #[test]
    fn a_dataset_is_unlocked_with_its_key_and_approval() {
        let pki = pki();
        let host = fake(&pki);
        let boot = host.passwords().unwrap().boot_id;
        let unlock = |dataset: &str, key: &[u8], approval: Option<&Approval>| {
            host.unlock(dataset, key, approval, "t").map_err(|e| e.kind)
        };
        let ok = approve_digest(&pki, &unlock_digest("tank/a", &boot));
        assert_eq!(
            unlock("tank/a", b"right", None),
            Err(ErrorKind::Precondition)
        );
        assert_eq!(
            unlock("tank/b", b"right", Some(&ok)),
            Err(ErrorKind::Precondition)
        );
        assert_eq!(unlock("-a", b"right", Some(&ok)), Err(ErrorKind::Invalid));
        assert_eq!(unlock("tank/a", b"", Some(&ok)), Err(ErrorKind::Invalid));
        assert_eq!(
            unlock("tank/a", &[0; 515], Some(&ok)),
            Err(ErrorKind::Invalid)
        );
        let wrong = host.unlock("tank/a", b"wrong", Some(&ok), "t").unwrap_err();
        assert!(wrong.to_string().contains("Incorrect key"), "{wrong}");
        let unmounted = host.unlock("tank/a", b"right", Some(&ok), "t").unwrap_err();
        assert!(
            unmounted.to_string().contains("is unlocked, but"),
            "{unmounted}"
        );
        host.zfs.create_pool(&tank()).unwrap();
        unlock("tank/a", b"right", Some(&ok)).unwrap();
    }

    #[test]
    fn workloads_are_restarted_only_with_a_signature_for_that() {
        let pki = pki();
        let host = fake(&pki);
        let cfg = Config::from_yaml(&format!(
            "version: v1alpha1\nworkloads: [ {{ name: web, image: \"ghcr.io/a/b:1@sha256:{:064}\" }} ]\n",
            1
        ))
        .unwrap();
        let plan = host.plan(&cfg).unwrap();
        assert!(host.workloads().unwrap().workloads.is_empty());
        host.apply(&cfg, Some(&approve(&pki, &plan)), "t").unwrap();
        let state = |h: &Local| h.workloads().unwrap().workloads[0].status.state;
        assert_eq!(state(&host), workloads::State::Running);

        let boot = host.workloads().unwrap().boot_id;
        let stop = approve_digest(&pki, &workload_digest("stop", "web", &boot));
        for (name, action, approval, kind) in [
            ("web", Action::Stop, None, ErrorKind::Precondition),
            ("web", Action::Restart, Some(&stop), ErrorKind::Precondition),
            ("other", Action::Stop, Some(&stop), ErrorKind::Invalid),
        ] {
            let err = host
                .act_on_workload(name, action, approval, "t")
                .unwrap_err();
            assert_eq!(err.kind, kind, "{name} {action:?}: {err}");
        }
        assert_eq!(state(&host), workloads::State::Running);
        host.act_on_workload("web", Action::Stop, Some(&stop), "t")
            .unwrap();
        assert_eq!(state(&host), workloads::State::Stopped);

        let lines = host.workload_logs("web", None, 1).unwrap();
        assert_eq!(lines[0].message, "web line 1");
        assert!(host.workload_logs("--file=/x", None, 1).is_err());
    }

    #[test]
    fn maintenance_mode_is_a_reboot_of_its_own_and_changes_only_the_version() {
        let pki = pki();
        let host = fake(&pki);
        let u = host.updates(false).unwrap();
        let plain = approve_digest(&pki, &reboot_digest(false, &u.boot_id));
        let err = host.reboot(true, Some(&plain), "t").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition, "{err}");
        let reboot = approve_digest(&pki, &reboot_digest(true, &u.boot_id));
        host.reboot(true, Some(&reboot), "t").unwrap();

        let host = fake(&pki).with_maintenance(true);
        let cfg = Config::from_yaml(MIRROR).unwrap();
        for err in [
            host.plan(&cfg).unwrap_err(),
            host.apply(&cfg, None, "t").unwrap_err(),
            host.unlock("tank/a", b"key", None, "t").unwrap_err(),
            host.act_on_workload("web", Action::Start, None, "t")
                .unwrap_err(),
            host.provisioned("k8s", None).unwrap_err(),
            host.offers("backup").unwrap_err(),
        ] {
            assert_eq!(err.message, os::IN_MAINTENANCE);
        }
        host.pools().unwrap();
        let u = host.updates(true).unwrap();
        let up = approve_digest(&pki, &upgrade_digest("0.2.0", &u.boot_id));
        host.upgrade("0.2.0", Some(&up), "t").unwrap();
        let reboot = approve_digest(&pki, &reboot_digest(false, &u.boot_id));
        host.reboot(false, Some(&reboot), "t").unwrap();
    }

    #[test]
    fn reboots_refuse_a_version_that_cant_read_the_pools() {
        let pki = pki();
        let dir = tempfile::tempdir().unwrap();
        let zfs = Arc::new(FakeZfs::new());
        let host = Local::new(
            Arc::new(FakeInventory::new(vec![
                (
                    FakeInventory::disk("sda", "0x1", "FAKE0000", 4 << 40),
                    vec![],
                ),
                (
                    FakeInventory::disk("sdb", "0x2", "FAKE0001", 4 << 40),
                    vec![],
                ),
            ])),
            zfs.clone(),
            Verifier::new(pki.ca.cert.as_bytes(), "nas").unwrap(),
        )
        .with_os(Arc::new(os::FakeOs::new("0.1.0", Some("0.2.0"))))
        .with_zfs_features(dir.path());
        let cfg = Config::from_yaml(MIRROR).unwrap();
        let plan = host.plan(&cfg).unwrap();
        host.apply(&cfg, Some(&approve(&pki, &plan)), "t").unwrap();
        zfs.set_features("tank", &["async_destroy", "lz4_compress", "fast_dedup"]);
        let list = dir.path().join("nook_0.2.0.zfs-features");
        std::fs::write(&list, "# OpenZFS 2.2\nasync_destroy\nlz4_compress\n").unwrap();

        let u = host.updates(true).unwrap();
        let ok = approve_digest(&pki, &upgrade_digest("0.2.0", &u.boot_id));
        host.upgrade("0.2.0", Some(&ok), "t").unwrap();
        let reboot = approve_digest(&pki, &reboot_digest(false, &u.boot_id));
        let err = host.reboot(false, Some(&reboot), "t").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition);
        assert!(err.message.contains("pool tank: fast_dedup"), "{err}");
        assert!(!list.exists());

        // Marked bad, 0.2.0 is passed over and the host comes back on 0.1.0.
        host.reboot(false, Some(&reboot), "t").unwrap();
        assert_eq!(host.updates(true).unwrap().running, "0.1.0");
    }

    #[test]
    fn an_apply_makes_up_for_a_refresh_that_failed() {
        let pki = pki();
        let sys = Arc::new(nook_plan::FakeSystem::new("nas"));
        let zfs = Arc::new(FakeZfs::new());
        let mut host = fake(&pki).with_system(sys.clone());
        host.zfs = zfs.clone();
        let apply = |size: &str| {
            let yaml = format!("{MIRROR}  volumes: [ {{ name: tank/vm, size: {size} }} ]\n");
            let cfg = Config::from_yaml(&yaml).unwrap();
            let plan = host.plan(&cfg).unwrap();
            let approval = (!plan.is_noop()).then(|| approve(&pki, &plan));
            host.apply(&cfg, approval.as_ref(), "t")
        };
        apply("10G").unwrap();
        apply("10G").unwrap();
        assert_eq!(sys.nvme_refreshed(), 0, "nothing is owed");

        // A size that ZFS refuses leaves nothing owed.
        zfs.fail_next("volsize");
        apply("12G").unwrap_err();
        apply("10G").unwrap();
        assert_eq!(sys.nvme_refreshed(), 0, "nothing grew");

        sys.fail_nvme_refresh();
        apply("12G").unwrap_err();
        // The volume has its size, so nothing is left to plan.
        apply("12G").unwrap();
        assert_eq!(sys.nvme_refreshed(), 1);
        apply("12G").unwrap();
        assert_eq!(sys.nvme_refreshed(), 1);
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
                .contains("nook_pool_healthy{pool=\"tank\"} 1")
        );
    }
}
