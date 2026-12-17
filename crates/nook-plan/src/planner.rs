use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use nook_config::{
    Config, Deployment, DiskRef, ExtraVdev, ID_BASE, Layout, Pool as PoolCfg, PoolMode, Reference,
    Workload, props,
};
use nook_zfs::{Pool, Vdev};

use crate::observe::{ObservedDisk, matches};
use crate::{Observed, Plan, Step};

const MAX_UNMANAGED_LISTED: usize = 10;

#[derive(Default)]
struct Planner<'a> {
    wipes: Vec<Step>,
    creates: Vec<Step>,
    imports: Vec<Step>,
    replaces: Vec<Step>,
    vdevs: Vec<Step>,
    spares: Vec<Step>,
    datasets: Vec<Step>,
    blockers: Vec<String>,
    warnings: Vec<String>,
    wipe_allowed: BTreeSet<&'a str>,
    wipe_used: BTreeSet<String>,
    /// Pools that already exist and are imported, so their datasets can be reconciled.
    live: BTreeSet<String>,
    /// Pools this plan creates: every configured dataset in them is new.
    created: BTreeSet<String>,
    /// Pools that have datasets in the config.
    with_datasets: BTreeSet<&'a str>,
    /// GUIDs of pools the config imports.
    import_guids: BTreeSet<u64>,
    /// Disks claimed so far in this plan, by kernel name, with what claimed them.
    claimed: BTreeMap<String, String>,
}

/// Compute the plan that moves the observed host to the config.
pub fn plan(cfg: &Config, obs: &Observed) -> Plan {
    let mut p = Planner {
        wipe_allowed: cfg.storage.wipe.iter().map(|w| w.serial.as_str()).collect(),
        with_datasets: (cfg.storage.datasets.iter().map(|d| d.pool()))
            .chain(cfg.storage.volumes.iter().map(|v| v.pool()))
            .collect(),
        import_guids: cfg
            .storage
            .pools
            .iter()
            .filter(|p| p.mode == PoolMode::Import)
            .filter_map(|p| p.guid_u64())
            .collect(),
        ..Planner::default()
    };
    for pool in &cfg.storage.pools {
        match pool.mode {
            PoolMode::Import => p.import_pool(pool, obs),
            PoolMode::Create => {
                // Properties of the pool's root dataset go to `zpool create -O`.
                let root = cfg
                    .storage
                    .datasets
                    .iter()
                    .find(|d| d.name == pool.name)
                    .map(|d| normalized(&d.properties))
                    .unwrap_or_default();
                p.create_pool(pool, &root, obs)
            }
        }
    }
    p.datasets(cfg, obs);
    p.volumes(cfg, obs);
    let workloads = p.workloads(cfg, obs);
    for w in &cfg.storage.wipe {
        if !p.wipe_used.contains(&w.serial) {
            p.warnings.push(format!(
                "storage.wipe serial {} is not needed: no pool being created claims it with existing data",
                w.serial
            ));
        }
    }

    let steps = [
        p.wipes,
        p.creates,
        p.imports,
        p.replaces,
        p.vdevs,
        p.spares,
        p.datasets,
        system_steps(cfg, obs),
        workloads,
    ]
    .concat();
    Plan::new(steps, p.blockers, p.warnings)
}

/// The hostname, if the config sets one, and Nook's networkd files and
/// snapshot policies, which always match the config: interfaces it no longer
/// names lose their files.
fn system_steps(cfg: &Config, obs: &Observed) -> Vec<Step> {
    let mut steps = Vec::new();
    if let Some(h) = &cfg.host.hostname
        && obs.hostname.as_ref() != Some(h)
    {
        steps.push(Step::SetHostname {
            from: obs.hostname.clone(),
            to: h.clone(),
        });
    }
    let want = crate::system::network_files(&cfg.host.network);
    let mut network = Vec::new();
    for ((file, (interface, content)), n) in want.iter().zip(&cfg.host.network.interfaces) {
        if obs.network_files.get(file) != Some(content) {
            network.push(Step::WriteNetworkFile {
                file: file.clone(),
                interface: interface.clone(),
                summary: crate::system::summary(n),
                content: content.clone(),
            });
        }
    }
    for file in obs.network_files.keys().filter(|f| !want.contains_key(*f)) {
        network.push(Step::RemoveNetworkFile { file: file.clone() });
    }
    if !network.is_empty() {
        network.push(Step::RestartNetwork);
    }
    steps.extend(network);
    let keep = cfg.storage.snapshot_retention();
    if obs.snapshot_retention != keep {
        steps.push(Step::SetSnapshotRetention {
            from: obs.snapshot_retention.clone(),
            to: keep,
        });
    }
    if obs.replication != cfg.storage.replication {
        steps.push(Step::SetReplication {
            from: obs.replication.clone(),
            to: cfg.storage.replication.clone(),
        });
    }
    if obs.provisioners != cfg.storage.provisioning {
        steps.push(Step::SetProvisioning {
            from: obs.provisioners.clone(),
            to: cfg.storage.provisioning.clone(),
        });
    }
    if obs.log_destinations != cfg.host.logging.destinations {
        steps.push(Step::SetLogDestinations {
            from: obs.log_destinations.clone(),
            to: cfg.host.logging.destinations.clone(),
        });
    }
    if obs.nfs_exports != cfg.shares.nfs {
        steps.push(Step::SetNfsExports {
            from: obs.nfs_exports.clone(),
            to: cfg.shares.nfs.clone(),
        });
    }
    let nvme = cfg.nvme_targets();
    if obs.nvme != nvme {
        steps.push(Step::SetNvmeShares {
            from: obs.nvme.clone(),
            to: nvme,
        });
    }
    let iscsi = cfg.iscsi_targets();
    if obs.iscsi != iscsi {
        steps.push(Step::SetIscsiShares {
            from: obs.iscsi.clone(),
            to: iscsi,
        });
    }
    steps
}

impl<'a> Planner<'a> {
    fn resolve<'o>(
        &mut self,
        pool: &str,
        r: &DiskRef,
        obs: &'o Observed,
    ) -> Option<&'o ObservedDisk> {
        let found: Vec<&ObservedDisk> = obs.disks.iter().filter(|d| matches(&d.disk, r)).collect();
        match found[..] {
            [d] => Some(d),
            [] => {
                self.blockers
                    .push(format!("pool {pool}: no disk with {r} is attached"));
                None
            }
            _ => {
                let names: Vec<&str> = found.iter().map(|d| d.disk.name.as_str()).collect();
                self.blockers.push(format!(
                    "pool {pool}: {r} matches more than one disk ({}); use a wwn",
                    names.join(", ")
                ));
                None
            }
        }
    }

    /// Check that a disk may be written to for `pool`, adding a wipe step if allowed.
    /// Returns the device path to use and the disk's kernel name.
    fn claim(&mut self, pool: &str, r: &DiskRef, obs: &Observed) -> Option<(PathBuf, String)> {
        let od = self.resolve(pool, r, obs)?;
        let name = &od.disk.name;
        if let Some(prev) = self.claimed.insert(name.clone(), format!("{r}")) {
            self.blockers.push(format!(
                "pool {pool}: {r} and {prev} are the same disk ({name})"
            ));
            return None;
        }
        if let Some(owner) = &od.member_of {
            self.blockers.push(format!(
                "pool {pool}: {r} ({name}) is already part of pool {owner}"
            ));
            return None;
        }
        if let Some((exported, guid)) = &od.exported_member_of
            && self.import_guids.contains(guid)
        {
            self.blockers.push(format!(
                    "pool {pool}: {r} ({name}) belongs to exported pool {exported} (guid {guid}), which this config imports"
                ));
            return None;
        }
        let sigs = match &od.signatures {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                self.blockers
                    .push(format!("pool {pool}: cannot read {r} ({name}): {e}"));
                return None;
            }
            None => {
                self.blockers.push(format!(
                    "pool {pool}: {r} ({name}) was not probed for existing data"
                ));
                return None;
            }
        };
        if !sigs.is_empty() {
            let list: Vec<String> = sigs.iter().map(ToString::to_string).collect();
            match od.disk.serial.as_deref() {
                Some(serial) if self.wipe_allowed.contains(serial) => {
                    self.wipe_used.insert(serial.to_string());
                    self.wipes.push(Step::WipeDisk {
                        disk: name.clone(),
                        serial: serial.to_string(),
                        device: od.disk.path.clone(),
                        signatures: sigs.clone(),
                    });
                }
                Some(serial) => self.blockers.push(format!(
                    "pool {pool}: {r} ({name}) holds existing data ({}); to destroy it, add `{{ serial: {serial} }}` to storage.wipe",
                    list.join(", ")
                )),
                None => self.blockers.push(format!(
                    "pool {pool}: {r} ({name}) holds existing data ({}) and has no serial, so it cannot be approved for wiping; clear it by hand",
                    list.join(", ")
                )),
            }
        }
        Some((od.disk.stable_path().to_path_buf(), name.clone()))
    }

    fn import_pool(&mut self, pool: &PoolCfg, obs: &Observed) {
        let guid = pool.guid_u64().expect("validated: import has a guid");
        if let Some(live) = obs.pools.iter().find(|p| p.guid == guid) {
            if live.name != pool.name {
                self.blockers.push(format!(
                    "pool guid {guid} is imported as {}, but the config calls it {}",
                    live.name, pool.name
                ));
                return;
            }
            if live.read_only != pool.read_only {
                self.warnings.push(format!(
                    "pool {} is imported {}; changing that needs an export and re-import, which Nook does not do automatically",
                    pool.name,
                    if live.read_only { "read-only" } else { "read-write" }
                ));
            }
            self.members(pool, live, obs);
            self.add_spares(pool, obs);
            self.live.insert(pool.name.clone());
        } else if let Some(other) = obs.pools.iter().find(|p| p.name == pool.name) {
            self.blockers.push(format!(
                "a different pool named {} (guid {}) is imported; expected guid {guid}",
                pool.name, other.guid
            ));
        } else if let Some(found) = obs.importable.iter().find(|p| p.guid == guid) {
            let status = found.status.as_deref().unwrap_or_default();
            if found.state == "UNAVAIL" || found.state == "FAULTED" {
                self.blockers.push(format!(
                    "pool {} (guid {guid}) is {} and cannot be imported: {status}",
                    pool.name, found.state
                ));
                return;
            }
            let (name, read_only) = (pool.name.clone(), pool.read_only);
            self.imports
                .push(if status.contains("last accessed by another system") {
                    self.warnings.push(format!(
                        "pool {name}: exporting it on the system that used it last is safer than taking it over"
                    ));
                    Step::TakeOverPool {
                        pool: name,
                        guid,
                        read_only,
                    }
                } else {
                    Step::ImportPool {
                        pool: name,
                        guid,
                        read_only,
                    }
                });
            if !pool.spares.is_empty()
                || !pool.extra_vdevs.is_empty()
                || self.with_datasets.contains(pool.name.as_str())
            {
                self.warnings.push(format!(
                    "extra vdevs, spares and datasets of pool {} are reconciled once it is imported; apply again afterwards",
                    pool.name
                ));
            }
        } else {
            self.blockers.push(format!(
                "pool {} (guid {guid}) is neither imported nor found on any attached disk",
                pool.name
            ));
        }
    }

    fn create_pool(
        &mut self,
        pool: &PoolCfg,
        root_properties: &BTreeMap<String, String>,
        obs: &Observed,
    ) {
        if let Some(live) = obs.pools.iter().find(|p| p.name == pool.name) {
            self.warnings.push(format!(
                "pool {} already exists; set mode: import and guid: \"{}\" so it can never be created again",
                pool.name, live.guid
            ));
            self.members(pool, live, obs);
            self.add_spares(pool, obs);
            self.live.insert(pool.name.clone());
            return;
        }
        if let Some(found) = obs.importable.iter().find(|p| p.name == pool.name) {
            self.blockers.push(format!(
                "a pool named {} already exists on the attached disks; to bring it back instead of creating a new one, set mode: import and guid: \"{}\"",
                pool.name, found.guid
            ));
            return;
        }
        let before = self.blockers.len();
        let (devices, disks): (Vec<PathBuf>, Vec<String>) = pool
            .disks
            .iter()
            .filter_map(|r| self.claim(&pool.name, r, obs))
            .unzip();
        let (spares, spare_disks): (Vec<PathBuf>, Vec<String>) = pool
            .spares
            .iter()
            .filter_map(|r| self.claim(&pool.name, r, obs))
            .unzip();
        if self.blockers.len() > before {
            return;
        }
        let layout = pool.layout.expect("validated: create has a layout");
        let vdev_type = layout.vdev_keyword().map(String::from);
        let first = match layout {
            Layout::Stripe => disks.len(),
            _ => 1,
        };
        for (i, v) in pool.extra_vdevs.iter().enumerate() {
            self.add_vdev(pool, &vdev_type, v, first + i + 1, obs);
        }
        self.creates.push(Step::CreatePool {
            pool: pool.name.clone(),
            vdev_type,
            disks,
            spare_disks,
            root_properties: root_properties
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            devices,
            spares,
            properties: pool.properties.clone(),
        });
        self.created.insert(pool.name.clone());
    }

    /// Replace the pool's devices the config no longer names with configured
    /// disks that aren't in the pool, when there are as many of each. They pair
    /// up in order. Anything else is ambiguous and only warned about.
    ///
    /// Extra vdevs the pool has none of are added. Their disks never replace others.
    /// One disk more than a mirror or raidz has widens it.
    fn members(&mut self, pool: &PoolCfg, live: &Pool, obs: &Observed) {
        let named: BTreeSet<&str> = obs
            .disks
            .iter()
            .filter(|d| {
                pool.data_disks()
                    .chain(&pool.spares)
                    .any(|r| matches(&d.disk, r))
            })
            .flat_map(|d| &d.member_devices)
            .map(String::as_str)
            .collect();
        let old: Vec<&str> = live
            .status
            .vdevs
            .iter()
            .flat_map(settled_leaves)
            .filter(|name| !named.contains(name))
            .collect();

        let data: BTreeSet<&str> = live
            .status
            .vdevs
            .iter()
            .flat_map(Vdev::leaves)
            .map(|v| v.name.as_str())
            .collect();
        let (added, present): (Vec<&ExtraVdev>, Vec<&ExtraVdev>) =
            pool.extra_vdevs.iter().partition(|v| {
                let mut attached = obs
                    .disks
                    .iter()
                    .filter(|d| v.disks.iter().any(|r| matches(&d.disk, r)))
                    .peekable();
                // One whose disks are all gone may be what the pool is missing.
                (old.is_empty() || attached.peek().is_some())
                    && !attached
                        .flat_map(|d| &d.member_devices)
                        .any(|m| data.contains(m.as_str()))
            });

        let mut new = Vec::new();
        let mut missing = false;
        for r in pool
            .disks
            .iter()
            .chain(present.into_iter().flat_map(|v| &v.disks))
        {
            match obs.disks.iter().find(|d| matches(&d.disk, r)) {
                Some(d) if d.member_of.as_deref() == Some(pool.name.as_str()) => {}
                Some(d) => new.push((r, d.disk.name.as_str())),
                None => {
                    missing = true;
                    self.warnings.push(format!(
                        "pool {}: configured disk {r} is not attached",
                        pool.name
                    ));
                }
            }
        }
        if !added.is_empty() {
            let mismatch = if !old.is_empty() {
                Some(format!(
                    "the config must name every disk the pool has, and doesn't name {}; \
                     to replace all disks of an extra vdev instead, list the new ones in disks",
                    old.join(", ")
                ))
            } else if missing || !new.is_empty() {
                Some("the config names other disks that aren't in the pool".into())
            } else {
                None
            };
            self.expand(pool, live, &added, mismatch, obs);
        }
        if new.is_empty() {
            return;
        }
        if let [(r, _)] = new[..]
            && old.is_empty()
            && !missing
            && let Some((vdev, width)) = widened(pool, live, r, obs)
        {
            if let Err(why) = fit(pool, live) {
                self.blockers
                    .push(format!("pool {}: can't add a disk: {why}", pool.name));
            } else if let Some((device, disk)) = self.claim(&pool.name, r, obs) {
                self.vdevs.push(Step::AttachDisk {
                    pool: pool.name.clone(),
                    vdev,
                    device,
                    disk,
                    width,
                });
            }
            return;
        }
        if missing || old.len() != new.len() {
            for (r, name) in new {
                self.warnings.push(format!(
                    "pool {}: configured disk {r} ({name}) is not part of the pool",
                    pool.name
                ));
            }
            if !old.is_empty() {
                self.warnings.push(format!(
                    "pool {}: to replace a disk, put the new one in its place in the config; not named there now: {}",
                    pool.name,
                    old.join(", ")
                ));
            } else if !missing {
                self.warnings.push(format!(
                    "pool {}: to add a vdev, list its disks in extraVdevs, not among those of another; \
                     to widen a mirror or raidz, add one disk at a time",
                    pool.name
                ));
            }
            return;
        }
        for (old, (r, _)) in old.into_iter().zip(new) {
            if let Some((device, disk)) = self.claim(&pool.name, r, obs) {
                self.replaces.push(Step::ReplaceDisk {
                    pool: pool.name.clone(),
                    old: old.to_string(),
                    old_disk: obs
                        .disks
                        .iter()
                        .find(|d| d.member_devices.iter().any(|m| m == old))
                        .map(|d| d.disk.name.clone()),
                    device,
                    disk,
                });
            }
        }
    }

    /// Add vdevs to an existing pool, if it is fit for that, they are like the
    /// ones it has, and the config is right about the rest: `mismatch` says why not.
    fn expand(
        &mut self,
        pool: &PoolCfg,
        live: &Pool,
        added: &[&ExtraVdev],
        mismatch: Option<String>,
        obs: &Observed,
    ) {
        let shape = shape(pool, live).and_then(|s| mismatch.map_or(Ok(s), Err));
        let (vdev_type, width) = match shape {
            Ok(s) => s,
            Err(why) => {
                self.blockers
                    .push(format!("pool {}: can't add a vdev: {why}", pool.name));
                return;
            }
        };
        for (i, v) in added.iter().enumerate() {
            if v.disks.len() == width {
                let vdevs = live.status.vdevs.len() + i + 1;
                self.add_vdev(pool, &vdev_type, v, vdevs, obs);
            } else {
                self.blockers.push(format!(
                    "pool {}: can't add a vdev: its {} vdevs have {width} disk(s) each, and the new one has {}",
                    pool.name,
                    vdev_type.as_deref().unwrap_or("single-disk"),
                    v.disks.len()
                ));
            }
        }
    }

    fn add_vdev(
        &mut self,
        pool: &PoolCfg,
        vdev_type: &Option<String>,
        vdev: &ExtraVdev,
        vdevs: usize,
        obs: &Observed,
    ) {
        let before = self.blockers.len();
        let (devices, disks) = vdev
            .disks
            .iter()
            .filter_map(|r| self.claim(&pool.name, r, obs))
            .unzip();
        if self.blockers.len() == before {
            self.vdevs.push(Step::AddVdev {
                pool: pool.name.clone(),
                vdev_type: vdev_type.clone(),
                devices,
                disks,
                vdevs,
            });
        }
    }

    fn add_spares(&mut self, pool: &PoolCfg, obs: &Observed) {
        for r in &pool.spares {
            let already = obs
                .disks
                .iter()
                .any(|d| matches(&d.disk, r) && d.member_of.as_deref() == Some(pool.name.as_str()));
            if already {
                continue;
            }
            if let Some((device, disk)) = self.claim(&pool.name, r, obs) {
                self.spares.push(Step::AddSpare {
                    pool: pool.name.clone(),
                    device,
                    disk,
                });
            }
        }
    }

    fn volumes(&mut self, cfg: &Config, obs: &Observed) {
        for v in &cfg.storage.volumes {
            let (name, pool) = (&v.name, v.pool());
            let size = v.bytes().expect("validated");
            let block = v.block_bytes().expect("validated");
            // Partitions in a volume are its user's. The host has no business
            // reading them, or finding a pool or filesystem in one.
            let mut properties = normalized(&v.properties);
            properties.insert("volmode".into(), "dev".into());

            let exists = self.live.contains(pool)
                && (obs.datasets.get(pool)).is_some_and(|names| names.contains(name));
            if !exists {
                if self.live.contains(pool) || self.created.contains(pool) {
                    properties.insert("volblocksize".into(), block.to_string());
                    self.datasets.push(Step::CreateVolume {
                        volume: name.clone(),
                        size,
                        sparse: v.sparse,
                        properties,
                    });
                }
                continue;
            }
            let live = obs.properties.get(name);
            let have = |key: &str| live.and_then(|l| l.get(key)).map(|v| v.value.clone());
            let number = |key: &str| have(key).and_then(|v| v.parse::<u64>().ok());
            let Some(was) = number("volsize") else {
                self.blockers.push(format!(
                    "volume {name}: there is a dataset with that name that isn't a volume"
                ));
                continue;
            };
            if v.block_size.is_some() && number("volblocksize") != Some(block) {
                self.blockers.push(format!(
                    "volume {name}: blockSize can only be set when the volume is created (is {}, want {})",
                    number("volblocksize").map_or("unknown".into(), crate::size),
                    crate::size(block)
                ));
            }
            if size < was {
                self.blockers.push(format!(
                    "volume {name}: shrinking it from {} to {} would cut off data; Nook doesn't",
                    crate::size(was),
                    crate::size(size)
                ));
                continue;
            }
            if size > was {
                self.datasets.push(Step::GrowVolume {
                    volume: name.clone(),
                    from: was,
                    to: size,
                });
            }
            let reserved = number("refreservation").unwrap_or(0);
            let wrong = if v.sparse {
                (reserved > 0).then_some("none")
            } else {
                (reserved < was).then_some("auto")
            };
            if let Some(to) = wrong {
                properties.insert("refreservation".into(), to.into());
            }
            for (key, want) in properties {
                let have = have(&key);
                if have.as_deref() != Some(want.as_str()) {
                    self.datasets.push(Step::SetProperty {
                        dataset: name.clone(),
                        property: key,
                        from: have,
                        to: want,
                    });
                }
            }
        }
    }

    fn datasets(&mut self, cfg: &Config, obs: &Observed) {
        let mut wanted: Vec<_> = cfg.storage.datasets.iter().collect();
        // Parents sort before their children.
        wanted.sort_by(|a, b| a.name.cmp(&b.name));
        for ds in wanted {
            let pool = ds.pool();
            let exists = self.live.contains(pool)
                && obs
                    .datasets
                    .get(pool)
                    .is_some_and(|names| names.contains(&ds.name));
            if !exists {
                if ds.name == pool {
                    // A pool being created gets its root properties from `zpool create -O`.
                    continue;
                }
                if self.live.contains(pool) || self.created.contains(pool) {
                    self.datasets.push(Step::CreateDataset {
                        dataset: ds.name.clone(),
                        properties: normalized(&ds.properties),
                    });
                    if let Some(o) = &ds.owner {
                        self.datasets.push(Step::SetOwner {
                            dataset: ds.name.clone(),
                            from: None,
                            to: o.clone(),
                        });
                    }
                }
                continue;
            }
            // Nothing can be asked or changed about what's in it until it's unlocked.
            let locked = obs.unmounted.get(pool).is_some_and(|left| {
                left.iter()
                    .any(|(name, why)| *name == ds.name && why == nook_zfs::LOCKED)
            });
            if let Some(o) = ds.owner.as_ref().filter(|_| !locked) {
                let have = obs.owners.get(&ds.name).copied();
                let same = have.is_some_and(|(u, g, m)| {
                    u == o.uid && g == o.gid && o.mode_bits().is_none_or(|want| want == m)
                });
                if !same {
                    self.datasets.push(Step::SetOwner {
                        dataset: ds.name.clone(),
                        from: have,
                        to: o.clone(),
                    });
                }
            }
            let live = obs.properties.get(&ds.name);
            for (key, value) in &ds.properties {
                let want = props::normalize(key, value).expect("validated");
                let have = live.and_then(|l| l.get(key)).map(|v| v.value.clone());
                if have.as_deref() == Some(want.as_str()) {
                    continue;
                }
                if props::CREATE_ONLY.contains(&key.as_str()) {
                    self.blockers.push(format!(
                        "dataset {}: {key} can only be set when the dataset is created (is {}, want {value})",
                        ds.name,
                        have.as_deref().unwrap_or("unset")
                    ));
                    continue;
                }
                self.datasets.push(Step::SetProperty {
                    dataset: ds.name.clone(),
                    property: key.clone(),
                    from: have,
                    to: want,
                });
            }
        }

        let configured: BTreeSet<&str> = cfg
            .storage
            .datasets
            .iter()
            .map(|d| d.name.as_str())
            .chain(cfg.storage.volumes.iter().map(|v| v.name.as_str()))
            .collect();
        let mut unmanaged: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for pool in &self.live {
            for name in obs.datasets.get(pool).into_iter().flatten() {
                let provisioned = (cfg.storage.provisioning.iter()).any(|p| {
                    name.strip_prefix(&p.parent)
                        .is_some_and(|r| r.starts_with('/'))
                });
                if name != pool && !provisioned && !configured.contains(name.as_str()) {
                    unmanaged.entry(pool).or_default().push(name);
                }
            }
        }
        for (pool, left) in &obs.unmounted {
            if left.is_empty() {
                continue;
            }
            let mut shown: Vec<String> = left
                .iter()
                .take(MAX_UNMANAGED_LISTED)
                .map(|(name, why)| format!("{name} ({why})"))
                .collect();
            if left.len() > MAX_UNMANAGED_LISTED {
                shown.push("...".into());
            }
            self.warnings.push(format!(
                "pool {pool} has {} dataset(s) that Nook doesn't mount: {}",
                left.len(),
                shown.join(", ")
            ));
        }
        for (pool, names) in unmanaged {
            let mut shown: Vec<&str> = names.iter().take(MAX_UNMANAGED_LISTED).copied().collect();
            if names.len() > MAX_UNMANAGED_LISTED {
                shown.push("...");
            }
            self.warnings.push(format!(
                "pool {pool} has {} dataset(s) not in the config, left untouched: {}",
                names.len(),
                shown.join(", ")
            ));
        }
    }
}

/// Property values in the form `zfs get -p` reports, so a later plan sees them as converged.
/// The names of a vdev's devices, leaving out any that are being replaced.
/// What `image` names without its digest, unless it has no tag to go by.
fn without_digest(image: &Reference) -> String {
    let mut name = image.clone();
    if name.tag.is_some() {
        name.digest = None;
    }
    name.to_string()
}

impl Planner<'_> {
    /// Workloads no longer in the config stop before others take their ports.
    fn workloads(&mut self, cfg: &Config, obs: &Observed) -> Vec<Step> {
        let mut steps: Vec<_> = obs
            .workloads
            .iter()
            .filter(|d| !cfg.workloads.iter().any(|w| w.name == d.workload.name))
            .map(|d| Step::RemoveWorkload {
                name: d.workload.name.clone(),
            })
            .collect();
        let mut taken: BTreeSet<u32> = obs.workloads.iter().map(|d| d.id_base).collect();
        for w in &cfg.workloads {
            let from = obs.workloads.iter().find(|d| d.workload.name == w.name);
            let image: Reference = w.image.parse().expect("validated");
            let name = without_digest(&image);
            let digest = match (image.digest, from) {
                (Some(d), _) => d,
                (None, Some(old)) if old.workload.image == name => {
                    self.warnings.push(format!(
                        "workload {}: {name} couldn't be looked up, so it keeps the image it has",
                        w.name
                    ));
                    old.digest.clone()
                }
                (None, _) => {
                    self.blockers.push(format!(
                        "workload {}: {name} couldn't be looked up, so there is no digest to run",
                        w.name
                    ));
                    continue;
                }
            };
            for b in &w.bind {
                let known = cfg.storage.datasets.iter().any(|d| d.name == b.dataset)
                    || obs.datasets.values().flatten().any(|d| *d == b.dataset);
                if !known {
                    self.blockers.push(format!(
                        "workload {}: dataset {} doesn't exist; add it to storage.datasets to create it",
                        w.name, b.dataset
                    ));
                }
            }
            let id_base = from.map(|d| d.id_base).unwrap_or_else(|| {
                (ID_BASE..)
                    .step_by(1 << 16)
                    .find(|b| !taken.contains(b))
                    .expect("there are more IDs than workloads")
            });
            taken.insert(id_base);
            let to = Deployment {
                owner: w.owner(cfg),
                accounts: w.accounts(cfg),
                workload: Workload {
                    image: name,
                    ..w.clone()
                },
                digest,
                id_base,
            };
            if from != Some(&to) {
                steps.push(Step::DeployWorkload {
                    from: from.cloned().map(Box::new),
                    to: Box::new(to),
                });
            }
        }
        steps
    }
}

/// The mirror or raidz vdev that `new` widens, and its width with it: the one
/// that has all the other disks in `new`'s list in the config, and only those.
fn widened(pool: &PoolCfg, live: &Pool, new: &DiskRef, obs: &Observed) -> Option<(String, usize)> {
    let list = std::iter::once(&pool.disks)
        .chain(pool.extra_vdevs.iter().map(|v| &v.disks))
        .find(|l| l.contains(new))?;
    let devices: BTreeSet<&str> = obs
        .disks
        .iter()
        .filter(|d| list.iter().any(|r| r != new && matches(&d.disk, r)))
        .flat_map(|d| &d.member_devices)
        .map(String::as_str)
        .collect();
    let vdev = live.status.vdevs.iter().find(|v| {
        v.children.len() + 1 == list.len()
            && v.leaves().iter().all(|l| devices.contains(&l.name[..]))
    })?;
    let (kind, _) = vdev.name.rsplit_once('-')?;
    (matches!(kind, "mirror" | "raidz1" | "raidz2" | "raidz3")
        && pool.layout.is_none_or(|l| l.vdev_keyword() == Some(kind)))
    .then(|| (vdev.name.clone(), list.len()))
}

/// Whether a pool can get more disks now, or why not.
fn fit(pool: &PoolCfg, live: &Pool) -> Result<(), String> {
    if pool.read_only || live.read_only {
        return Err("it is read-only".into());
    }
    if live.health != "ONLINE" {
        return Err(format!("it is {}", live.health));
    }
    if live.status.resilvering() {
        return Err("it is resilvering".into());
    }
    if live.status.expanding() {
        return Err("a raidz vdev of it is still being expanded".into());
    }
    Ok(())
}

/// The type and width that all of a pool's data vdevs share, if it is fit to
/// get another. ZFS skips its own check of this when a pool's vdevs differ.
fn shape(pool: &PoolCfg, live: &Pool) -> Result<(Option<String>, usize), String> {
    fit(pool, live)?;
    let mut shapes = live.status.vdevs.iter().map(|v| match v.children.len() {
        0 => (None, 1),
        n => (v.name.rsplit_once('-').map(|(kind, _)| kind), n),
    });
    let first = shapes.next().ok_or("it has no data vdevs")?;
    if shapes.any(|s| s != first) {
        return Err("the vdevs it has differ in layout or number of disks".into());
    }
    match first {
        (None | Some("mirror" | "raidz1" | "raidz2" | "raidz3"), width) => {
            Ok((first.0.map(String::from), width))
        }
        (Some(kind), _) => Err(format!("Nook doesn't manage {kind} vdevs")),
    }
}

fn settled_leaves(v: &Vdev) -> Vec<&str> {
    if v.name.starts_with("replacing-") {
        vec![]
    } else if v.children.is_empty() {
        vec![&v.name]
    } else {
        v.children.iter().flat_map(settled_leaves).collect()
    }
}

fn normalized(p: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    p.iter()
        .map(|(k, v)| (k.clone(), props::normalize(k, v).expect("validated")))
        .collect()
}
