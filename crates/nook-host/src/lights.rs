//! Lights the fault light of every bay whose disk has failed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use nook_disks::{Bay, Inventory, is_lit, set_light};
use nook_zfs::{Vdev, Zfs};

use crate::smart::Reading;

/// A failed disk can disappear from the host along with the way to find its
/// bay, so this remembers where each pool device was last seen.
#[derive(Default)]
pub struct Lights {
    seen: BTreeMap<String, PathBuf>,
    /// Lights turned on for disks that are gone.
    absent: BTreeSet<PathBuf>,
}

fn failed(v: &Vdev) -> bool {
    matches!(
        v.state.as_str(),
        "FAULTED" | "DEGRADED" | "UNAVAIL" | "REMOVED"
    )
}

fn switch(file: &Path, on: bool, what: &str) {
    if is_lit(file).is_ok_and(|lit| lit == on) {
        return;
    }
    let state = if on { "on" } else { "off" };
    match set_light(file, on) {
        Ok(()) => tracing::info!("turned {state} the fault light of {what}"),
        Err(e) => tracing::warn!("turn {state} the fault light of {what}: {e}"),
    }
}

impl Lights {
    /// Make the fault lights match the disks' health.
    pub fn refresh(
        &mut self,
        inv: &dyn Inventory,
        zfs: &dyn Zfs,
        smart: &BTreeMap<String, Reading>,
    ) -> Result<(), String> {
        let disks = inv.disks().map_err(|e| e.to_string())?;
        let pools = zfs.pools().map_err(|e| e.to_string())?;
        let lights: BTreeMap<&str, PathBuf> = disks
            .iter()
            .filter_map(|d| {
                let Bay { fault, .. } = inv.bay(&d.name)?;
                Some((d.name.as_str(), fault?))
            })
            .collect();

        let mut bad: BTreeSet<String> = disks
            .iter()
            .filter(|d| smart.get(&d.name).is_some_and(|r| r.passed == Some(false)))
            .map(|d| d.name.clone())
            .collect();
        let mut absent = BTreeSet::new();
        let mut seen = BTreeMap::new();
        for p in &pools {
            let groups = p.status.groups.values().flatten();
            for v in p.status.vdevs.iter().chain(groups).flat_map(Vdev::leaves) {
                if let Some(disk) = inv.disk_for_path(Path::new(&v.name)) {
                    if let Some(light) = lights.get(disk.as_str()) {
                        seen.insert(v.name.clone(), light.clone());
                    }
                    if failed(v) {
                        bad.insert(disk);
                    }
                } else if let Some(light) = self.seen.get(&v.name) {
                    seen.insert(v.name.clone(), light.clone());
                    // Another disk may be in the bay by now.
                    if failed(v) && !lights.values().any(|l| l == light) {
                        absent.insert(light.clone());
                    }
                }
            }
        }

        for (disk, light) in &lights {
            switch(light, bad.contains(*disk), disk);
        }
        for light in &absent {
            switch(light, true, "a missing disk");
        }
        for light in self.absent.difference(&absent) {
            if !lights.values().any(|l| l == light) {
                switch(light, false, "an empty bay");
            }
        }
        (self.seen, self.absent) = (seen, absent);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use nook_disks::fake::FakeInventory;
    use nook_zfs::CreatePool;
    use nook_zfs::fake::FakeZfs;

    use super::*;

    struct Rig {
        dir: tempfile::TempDir,
        inv: FakeInventory,
        zfs: FakeZfs,
        lights: Lights,
    }

    impl Rig {
        /// A mirror of sda and sdb, with sdc unused, in bays a, b and c.
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let names = ["sda", "sdb", "sdc"];
            let inv = FakeInventory::new(
                names
                    .iter()
                    .map(|n| {
                        (
                            FakeInventory::disk(n, &format!("0x{n}"), n, 1 << 40),
                            vec![],
                        )
                    })
                    .collect(),
            );
            let rig = Self {
                inv,
                zfs: FakeZfs::new(),
                lights: Lights::default(),
                dir,
            };
            for n in names {
                std::fs::write(rig.bay(&n[2..]), "0").unwrap();
                rig.insert(n, &n[2..]);
            }
            rig.zfs
                .create_pool(&CreatePool {
                    name: "tank".into(),
                    vdev_type: Some("mirror".into()),
                    devices: vec![dev("sda"), dev("sdb")],
                    spares: vec![],
                    properties: BTreeMap::new(),
                    root_properties: BTreeMap::new(),
                })
                .unwrap();
            rig
        }

        fn bay(&self, bay: &str) -> PathBuf {
            self.dir.path().join(bay)
        }

        fn insert(&self, disk: &str, bay: &str) {
            self.inv.set_bay(
                disk,
                Bay {
                    enclosure: "e".into(),
                    slot: bay.into(),
                    fault: Some(self.bay(bay)),
                    locate: None,
                },
            );
        }

        /// The bays lit after a refresh.
        fn lit(&mut self, smart: &BTreeMap<String, Reading>) -> String {
            self.lights.refresh(&self.inv, &self.zfs, smart).unwrap();
            ["a", "b", "c"]
                .into_iter()
                .filter(|b| is_lit(&self.bay(b)).unwrap())
                .collect()
        }
    }

    fn dev(disk: &str) -> PathBuf {
        format!("/dev/disk/by-id/wwn-0x{disk}").into()
    }

    #[test]
    fn a_failing_disk_is_lit_until_it_recovers() {
        let mut r = Rig::new();
        let none = BTreeMap::new();
        assert_eq!(r.lit(&none), "");
        r.zfs.set_device_state(&dev("sdb"), "FAULTED");
        assert_eq!(r.lit(&none), "b");
        r.zfs.set_device_state(&dev("sdb"), "ONLINE");
        assert_eq!(r.lit(&none), "");

        let bad = Reading {
            passed: Some(false),
            ..Reading::default()
        };
        assert_eq!(r.lit(&[("sdc".to_string(), bad)].into()), "c");
    }

    #[test]
    fn a_dead_disks_bay_stays_lit_until_it_is_replaced() {
        let mut r = Rig::new();
        let none = BTreeMap::new();
        assert_eq!(r.lit(&none), "");
        r.inv.remove("sdb");
        r.zfs.set_device_state(&dev("sdb"), "REMOVED");
        assert_eq!(r.lit(&none), "b");
        assert_eq!(r.lit(&none), "b");

        // Replaced by the disk in bay c, so nothing is missing any more.
        r.zfs
            .replace("tank", dev("sdb").to_str().unwrap(), &dev("sdc"))
            .unwrap();
        assert_eq!(r.lit(&none), "");
    }

    #[test]
    fn a_new_disk_in_a_dead_disks_bay_turns_the_light_off() {
        let mut r = Rig::new();
        let none = BTreeMap::new();
        assert_eq!(r.lit(&none), "");
        r.inv.remove("sdb");
        r.zfs.set_device_state(&dev("sdb"), "REMOVED");
        assert_eq!(r.lit(&none), "b");
        r.insert("sdc", "b");
        assert_eq!(r.lit(&none), "");
    }
}
