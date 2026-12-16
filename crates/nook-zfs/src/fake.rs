//! In-memory ZFS for tests and development. Models only what Nook uses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::{
    CreatePool, Error, Importable, Pool, PoolStatus, PropValue, Result, Scan, Snapshot, Vdev, Zfs,
};

#[derive(Debug, Clone)]
struct FakePool {
    name: String,
    guid: u64,
    imported: bool,
    read_only: bool,
    health: String,
    vdev_type: Option<String>,
    /// How many disks each vdev of `vdev_type` has.
    widths: Vec<usize>,
    /// All vdevs' devices, vdev by vdev.
    devices: Vec<PathBuf>,
    spares: Vec<PathBuf>,
    features: Vec<String>,
    scan: Option<Scan>,
}

#[derive(Default)]
struct State {
    pools: Vec<FakePool>,
    datasets: BTreeMap<String, BTreeMap<String, String>>,
    /// Snapshot names, with when each was taken.
    snapshots: BTreeMap<String, u64>,
    next_guid: u64,
    calls: Vec<String>,
    fail: Option<String>,
    /// States of devices that aren't ONLINE.
    device_states: BTreeMap<PathBuf, String>,
    import_status: Option<String>,
    unmounted: Vec<(String, String)>,
}

#[derive(Default)]
pub struct FakeZfs {
    state: Mutex<State>,
}

const DEFAULTS: &[(&str, &str)] = &[
    ("atime", "on"),
    ("compression", "on"),
    ("mounted", "yes"),
    ("quota", "0"),
    ("recordsize", "131072"),
    ("refquota", "0"),
    ("reservation", "0"),
];

fn leaf(path: &Path, state: &str) -> Vdev {
    Vdev {
        name: path.display().to_string(),
        state: state.into(),
        read_errors: 0,
        write_errors: 0,
        checksum_errors: 0,
        note: None,
        children: Vec::new(),
    }
}

impl FakeZfs {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                next_guid: 1000,
                ..State::default()
            }),
        }
    }

    /// A pool that exists on `devices` but is not imported.
    pub fn add_exported_pool(&self, name: &str, guid: u64, devices: Vec<PathBuf>) {
        self.state.lock().unwrap().pools.push(FakePool {
            name: name.into(),
            guid,
            imported: false,
            read_only: false,
            health: "ONLINE".into(),
            vdev_type: None,
            widths: Vec::new(),
            devices,
            spares: Vec::new(),
            features: Vec::new(),
            scan: None,
        });
    }

    pub fn set_features(&self, pool: &str, features: &[&str]) {
        let mut st = self.state.lock().unwrap();
        if let Some(p) = st.pools.iter_mut().find(|p| p.name == pool) {
            p.features = features.iter().map(|f| f.to_string()).collect();
        }
    }

    pub fn add_snapshot(&self, name: &str, created: u64) {
        self.state
            .lock()
            .unwrap()
            .snapshots
            .insert(name.to_string(), created);
    }

    pub fn set_scan(&self, pool: &str, scan: Option<Scan>) {
        let mut st = self.state.lock().unwrap();
        if let Some(p) = st.pools.iter_mut().find(|p| p.name == pool) {
            p.scan = scan;
        }
    }

    /// What `zpool import` says about the pools that aren't imported.
    pub fn set_import_status(&self, status: &str) {
        self.state.lock().unwrap().import_status = Some(status.into());
    }

    /// Have `dataset` left unmounted, because `why`.
    pub fn leave_unmounted(&self, dataset: &str, why: &str) {
        let mut st = self.state.lock().unwrap();
        st.unmounted.push((dataset.into(), why.into()));
    }

    pub fn set_health(&self, pool: &str, health: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(p) = st.pools.iter_mut().find(|p| p.name == pool && p.imported) {
            p.health = health.into();
        }
    }

    pub fn set_device_state(&self, device: &Path, state: &str) {
        self.state
            .lock()
            .unwrap()
            .device_states
            .insert(device.into(), state.into());
    }

    /// Make the next mutating call whose name contains `op` fail.
    pub fn fail_next(&self, op: &str) {
        self.state.lock().unwrap().fail = Some(op.into());
    }

    /// Mutating calls made so far, for asserting what an apply did.
    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    fn import_as(&self, call: &str, guid: u64, read_only: bool) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("{call} {guid} readonly={read_only}"))?;
        let idx = st
            .pools
            .iter()
            .position(|p| !p.imported && p.guid == guid)
            .ok_or_else(|| Error::NotFound(format!("no importable pool with guid {guid}")))?;
        let name = st.pools[idx].name.clone();
        if st.pools.iter().any(|p| p.imported && p.name == name) {
            return Err(Error::Command {
                cmd: format!("import {guid}"),
                code: Some(1),
                stderr: format!("a pool with that name already exists: {name}"),
            });
        }
        st.pools[idx].imported = true;
        st.pools[idx].read_only = read_only;
        st.datasets.entry(name).or_default();
        Ok(())
    }

    fn record(&self, st: &mut State, call: String) -> Result<()> {
        if st.fail.as_deref().is_some_and(|op| call.contains(op)) {
            st.fail = None;
            return Err(Error::Command {
                cmd: call,
                code: Some(1),
                stderr: "injected failure".into(),
            });
        }
        st.calls.push(call);
        Ok(())
    }
}

fn imported<'a>(st: &'a mut State, pool: &str) -> Result<&'a mut FakePool> {
    st.pools
        .iter_mut()
        .find(|p| p.imported && p.name == pool)
        .ok_or_else(|| Error::NotFound(format!("pool {pool} is not imported")))
}

impl Zfs for FakeZfs {
    fn pools(&self) -> Result<Vec<Pool>> {
        let st = self.state.lock().unwrap();
        Ok(st
            .pools
            .iter()
            .filter(|p| p.imported)
            .map(|p| {
                let mut leaves: Vec<Vdev> = p
                    .devices
                    .iter()
                    .map(|d| leaf(d, st.device_states.get(d).map_or("ONLINE", |s| s)))
                    .collect();
                let vdevs = match &p.vdev_type {
                    Some(t) => p
                        .widths
                        .iter()
                        .enumerate()
                        .map(|(i, width)| Vdev {
                            children: leaves.drain(..width).collect(),
                            ..leaf(Path::new(&format!("{t}-{i}")), &p.health)
                        })
                        .collect(),
                    None => leaves,
                };
                let mut groups = BTreeMap::new();
                if !p.spares.is_empty() {
                    groups.insert(
                        "spares".to_string(),
                        p.spares.iter().map(|d| leaf(d, "AVAIL")).collect(),
                    );
                }
                Pool {
                    name: p.name.clone(),
                    guid: p.guid,
                    health: p.health.clone(),
                    size: 1 << 40,
                    allocated: 1 << 30,
                    free: (1 << 40) - (1 << 30),
                    read_only: p.read_only,
                    status: PoolStatus {
                        state: p.health.clone(),
                        scan: p
                            .scan
                            .as_ref()
                            .filter(|s| s.state == "SCANNING")
                            .map(|s| format!("{} in progress", s.function.to_lowercase())),
                        expand: None,
                        errors: Some("No known data errors".into()),
                        vdevs,
                        groups,
                    },
                }
            })
            .collect())
    }

    fn importable(&self) -> Result<Vec<Importable>> {
        let st = self.state.lock().unwrap();
        Ok(st
            .pools
            .iter()
            .filter(|p| !p.imported)
            .map(|p| Importable {
                name: p.name.clone(),
                guid: p.guid,
                state: "ONLINE".into(),
                status: st.import_status.clone(),
                devices: p.devices.iter().map(|d| d.display().to_string()).collect(),
            })
            .collect())
    }

    fn import(&self, guid: u64, read_only: bool) -> Result<()> {
        self.import_as("import", guid, read_only)
    }

    fn take_over(&self, guid: u64, read_only: bool) -> Result<()> {
        self.import_as("take over", guid, read_only)
    }

    fn mount(&self, pool: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("mount {pool}"))?;
        imported(&mut st, pool).map(drop)
    }

    fn unmounted(&self, _pool: &str) -> Result<Vec<(String, String)>> {
        Ok(self.state.lock().unwrap().unmounted.clone())
    }

    fn create_pool(&self, req: &CreatePool) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("create_pool {}", req.name))?;
        if st.pools.iter().any(|p| p.imported && p.name == req.name) {
            return Err(Error::Command {
                cmd: format!("create_pool {}", req.name),
                code: Some(1),
                stderr: "pool already exists".into(),
            });
        }
        let in_use = st
            .pools
            .iter()
            .flat_map(|p| p.devices.iter().chain(&p.spares))
            .any(|d| req.devices.contains(d) || req.spares.contains(d));
        if in_use {
            return Err(Error::Command {
                cmd: format!("create_pool {}", req.name),
                code: Some(1),
                stderr: "device is part of another pool".into(),
            });
        }
        st.next_guid += 1;
        let guid = st.next_guid;
        st.pools.push(FakePool {
            name: req.name.clone(),
            guid,
            imported: true,
            read_only: false,
            health: "ONLINE".into(),
            vdev_type: req.vdev_type.clone(),
            widths: vec![req.devices.len()],
            devices: req.devices.clone(),
            spares: req.spares.clone(),
            features: vec!["async_destroy".into(), "lz4_compress".into()],
            scan: None,
        });
        st.datasets
            .insert(req.name.clone(), req.root_properties.clone());
        Ok(())
    }

    fn add_spare(&self, pool: &str, device: &Path) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("add_spare {pool} {}", device.display()))?;
        imported(&mut st, pool)?.spares.push(device.to_path_buf());
        Ok(())
    }

    fn add_vdev(&self, pool: &str, vdev_type: Option<&str>, devices: &[PathBuf]) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(
            &mut st,
            format!("add_vdev {pool} {vdev_type:?} {}", devices.len()),
        )?;
        let p = imported(&mut st, pool)?;
        p.devices.extend_from_slice(devices);
        p.widths.push(devices.len());
        Ok(())
    }

    fn attach(&self, pool: &str, vdev: &str, device: &Path) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(
            &mut st,
            format!("attach {pool} {vdev} {}", device.display()),
        )?;
        let p = imported(&mut st, pool)?;
        let i = vdev
            .rsplit_once('-')
            .and_then(|(_, i)| i.parse::<usize>().ok())
            .filter(|i| *i < p.widths.len())
            .ok_or_else(|| Error::NotFound(format!("{vdev} is not in pool {pool}")))?;
        let end = p.widths[..=i].iter().sum();
        p.devices.insert(end, device.to_path_buf());
        p.widths[i] += 1;
        Ok(())
    }

    fn replace(&self, pool: &str, old: &str, device: &Path) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(
            &mut st,
            format!("replace {pool} {old} {}", device.display()),
        )?;
        let slot = imported(&mut st, pool)?
            .devices
            .iter_mut()
            .find(|d| *d == Path::new(old))
            .ok_or_else(|| Error::NotFound(format!("{old} is not in pool {pool}")))?;
        *slot = device.to_path_buf();
        Ok(())
    }

    fn datasets(&self, pool: &str) -> Result<Vec<String>> {
        let st = self.state.lock().unwrap();
        let prefix = format!("{pool}/");
        Ok(st
            .datasets
            .keys()
            .filter(|k| *k == pool || k.starts_with(&prefix))
            .cloned()
            .collect())
    }

    fn properties(&self, dataset: &str, keys: &[String]) -> Result<BTreeMap<String, PropValue>> {
        let st = self.state.lock().unwrap();
        let local = st
            .datasets
            .get(dataset)
            .ok_or_else(|| Error::NotFound(format!("dataset {dataset} does not exist")))?;
        Ok(keys
            .iter()
            .filter_map(|k| {
                let v = match local.get(k) {
                    Some(v) => PropValue {
                        value: v.clone(),
                        source: "local".into(),
                    },
                    None if k.contains(':') => return None,
                    None if k == "mountpoint" => PropValue {
                        value: format!("/{dataset}"),
                        source: "default".into(),
                    },
                    None => PropValue {
                        value: DEFAULTS
                            .iter()
                            .find(|(d, _)| d == k)
                            .map_or("-", |(_, v)| v)
                            .to_string(),
                        source: "default".into(),
                    },
                };
                Some((k.clone(), v))
            })
            .collect())
    }

    fn create_dataset(&self, name: &str, props: &BTreeMap<String, String>) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("create_dataset {name}"))?;
        let pool = name.split('/').next().unwrap_or(name);
        imported(&mut st, pool)?;
        if st.datasets.contains_key(name) {
            return Err(Error::Command {
                cmd: format!("create_dataset {name}"),
                code: Some(1),
                stderr: "dataset already exists".into(),
            });
        }
        let mut parent = String::new();
        for part in name.split('/') {
            if !parent.is_empty() {
                parent.push('/');
            }
            parent.push_str(part);
            st.datasets.entry(parent.clone()).or_default();
        }
        st.datasets.insert(name.to_string(), props.clone());
        Ok(())
    }

    fn set_property(&self, dataset: &str, key: &str, value: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("set {dataset} {key}={value}"))?;
        st.datasets
            .get_mut(dataset)
            .ok_or_else(|| Error::NotFound(format!("dataset {dataset} does not exist")))?
            .insert(key.into(), value.into());
        Ok(())
    }

    fn snapshots(&self, dataset: &str) -> Result<Vec<Snapshot>> {
        let st = self.state.lock().unwrap();
        if !st.datasets.contains_key(dataset) {
            return Err(Error::NotFound(format!("dataset {dataset} does not exist")));
        }
        let prefix = format!("{dataset}@");
        let mut snaps: Vec<Snapshot> = st
            .snapshots
            .iter()
            .filter(|(n, _)| n.starts_with(&prefix))
            .map(|(n, c)| Snapshot {
                name: n.clone(),
                created: *c,
                used: 1 << 20,
                referenced: 1 << 30,
            })
            .collect();
        snaps.sort_by_key(|s| s.created);
        Ok(snaps)
    }

    fn all_snapshots(&self) -> Result<Vec<Snapshot>> {
        let datasets: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .datasets
            .keys()
            .cloned()
            .collect();
        let mut all = Vec::new();
        for d in datasets {
            all.extend(self.snapshots(&d)?);
        }
        Ok(all)
    }

    /// Stamped with the real time.
    fn snapshot(&self, name: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("snapshot {name}"))?;
        let (dataset, _) = crate::one_snapshot(name)?
            .split_once('@')
            .unwrap_or_default();
        if !st.datasets.contains_key(dataset) {
            return Err(Error::NotFound(format!("dataset {dataset} does not exist")));
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        st.snapshots.insert(name.to_string(), now);
        Ok(())
    }

    fn destroy_snapshot(&self, name: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("destroy {name}"))?;
        crate::one_snapshot(name)?;
        st.snapshots
            .remove(name)
            .map(drop)
            .ok_or_else(|| Error::NotFound(format!("snapshot {name} does not exist")))
    }

    /// The right key is `right`.
    fn load_key(&self, dataset: &str, key: &[u8]) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("load_key {dataset}"))?;
        if key != b"right" {
            return Err(Error::Command {
                cmd: format!("load_key {dataset}"),
                code: Some(255),
                stderr: format!("Key load error: Incorrect key provided for '{dataset}'."),
            });
        }
        st.unmounted.retain(|(name, _)| name != dataset);
        Ok(())
    }

    fn rollback(&self, name: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("rollback {name}"))?;
        let (dataset, _) = crate::one_snapshot(name)?
            .split_once('@')
            .unwrap_or_default();
        let created = *st
            .snapshots
            .get(name)
            .ok_or_else(|| Error::NotFound(format!("snapshot {name} does not exist")))?;
        let prefix = format!("{dataset}@");
        if st
            .snapshots
            .iter()
            .any(|(n, c)| n.starts_with(&prefix) && *c > created)
        {
            return Err(Error::Command {
                cmd: format!("rollback {name}"),
                code: Some(1),
                stderr: "more recent snapshots or bookmarks exist".into(),
            });
        }
        Ok(())
    }

    /// Finishes at once, with no errors.
    fn scrub(&self, pool: &str) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        self.record(&mut st, format!("scrub {pool}"))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        imported(&mut st, pool)?.scan = Some(Scan {
            function: "SCRUB".into(),
            state: "FINISHED".into(),
            start_time: now,
            end_time: now,
            to_examine: 0,
            issued: 0,
            errors: 0,
        });
        Ok(())
    }

    fn scan(&self, pool: &str) -> Result<Option<Scan>> {
        let mut st = self.state.lock().unwrap();
        imported(&mut st, pool).map(|p| p.scan.clone())
    }

    fn features(&self, pool: &str) -> Result<Vec<String>> {
        let mut st = self.state.lock().unwrap();
        imported(&mut st, pool).map(|p| p.features.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_then_datasets() {
        let z = FakeZfs::new();
        z.add_exported_pool("tank", 7, vec!["/dev/sdb".into()]);
        assert_eq!(z.importable().unwrap().len(), 1);
        z.import(7, false).unwrap();
        assert!(z.importable().unwrap().is_empty());
        z.create_dataset(
            "tank/a/b",
            &[("recordsize".into(), "1048576".into())].into(),
        )
        .unwrap();
        assert_eq!(z.datasets("tank").unwrap(), ["tank", "tank/a", "tank/a/b"]);
        let p = z
            .properties(
                "tank/a/b",
                &["recordsize".into(), "atime".into(), "x:y".into()],
            )
            .unwrap();
        assert_eq!(p["recordsize"].value, "1048576");
        assert_eq!(p["atime"].source, "default");
        assert!(!p.contains_key("x:y"));
    }

    #[test]
    fn refuses_reused_devices() {
        let z = FakeZfs::new();
        z.add_exported_pool("old", 7, vec!["/dev/sdb".into()]);
        let err = z
            .create_pool(&CreatePool {
                name: "new".into(),
                vdev_type: None,
                devices: vec!["/dev/sdb".into()],
                spares: vec![],
                properties: BTreeMap::new(),
                root_properties: BTreeMap::new(),
            })
            .unwrap_err();
        assert!(err.to_string().contains("another pool"));
    }

    #[test]
    fn injected_failures_fire_once() {
        let z = FakeZfs::new();
        z.add_exported_pool("tank", 7, vec![]);
        z.fail_next("import");
        assert!(z.import(7, false).is_err());
        assert!(z.import(7, false).is_ok());
        assert_eq!(z.calls(), ["import 7 readonly=false"]);
    }
}
