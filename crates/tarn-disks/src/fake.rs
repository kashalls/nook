//! In-memory inventory for tests and development.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use crate::{Bay, Disk, Inventory, Signature, Usage};

#[derive(Default)]
pub struct FakeInventory {
    disks: Mutex<Vec<(Disk, Vec<Signature>)>>,
    wiped: Mutex<Vec<String>>,
    bays: Mutex<BTreeMap<String, Bay>>,
}

impl FakeInventory {
    pub fn new(disks: Vec<(Disk, Vec<Signature>)>) -> Self {
        Self {
            disks: Mutex::new(disks),
            wiped: Mutex::default(),
            bays: Mutex::default(),
        }
    }

    /// A disk at `/dev/<name>` with a by-id link derived from its WWN.
    pub fn disk(name: &str, wwn: &str, serial: &str, size_bytes: u64) -> Disk {
        Disk {
            name: name.into(),
            path: format!("/dev/{name}").into(),
            by_id: Some(format!("/dev/disk/by-id/wwn-{wwn}").into()),
            wwn: Some(crate::normalize_wwn(wwn)),
            serial: Some(serial.into()),
            model: Some("FAKE".into()),
            size_bytes,
            rotational: Some(true),
            removable: false,
        }
    }

    pub fn set_signatures(&self, name: &str, sigs: Vec<Signature>) {
        let mut disks = self.disks.lock().unwrap();
        if let Some((_, s)) = disks.iter_mut().find(|(d, _)| d.name == name) {
            *s = sigs;
        }
    }

    pub fn set_bay(&self, name: &str, bay: Bay) {
        self.bays.lock().unwrap().insert(name.into(), bay);
    }

    pub fn remove(&self, name: &str) {
        self.disks.lock().unwrap().retain(|(d, _)| d.name != name);
    }

    /// Names of disks wiped so far, in order.
    pub fn wiped(&self) -> Vec<String> {
        self.wiped.lock().unwrap().clone()
    }
}

impl Inventory for FakeInventory {
    fn disks(&self) -> io::Result<Vec<Disk>> {
        Ok(self
            .disks
            .lock()
            .unwrap()
            .iter()
            .map(|(d, _)| d.clone())
            .collect())
    }

    fn signatures(&self, disk: &Disk) -> io::Result<Vec<Signature>> {
        self.disks
            .lock()
            .unwrap()
            .iter()
            .find(|(d, _)| d.name == disk.name)
            .map(|(_, s)| s.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, disk.name.clone()))
    }

    fn wipe(&self, disk: &Disk) -> io::Result<()> {
        self.set_signatures(&disk.name, Vec::new());
        self.wiped.lock().unwrap().push(disk.name.clone());
        Ok(())
    }

    fn disk_for_path(&self, path: &Path) -> Option<String> {
        let p = path.to_str()?;
        self.disks.lock().unwrap().iter().find_map(|(d, _)| {
            let whole = [Some(d.path.as_path()), d.by_id.as_deref()];
            whole
                .into_iter()
                .flatten()
                .filter_map(Path::to_str)
                .any(|w| {
                    p.strip_prefix(w).is_some_and(|rest| {
                        rest.is_empty()
                            || rest.starts_with("-part")
                            || rest.chars().all(|c| c.is_ascii_digit())
                    })
                })
                .then(|| d.name.clone())
        })
    }

    fn bay(&self, disk: &str) -> Option<Bay> {
        self.bays.lock().unwrap().get(disk).cloned()
    }

    fn empty_bays(&self) -> Vec<Bay> {
        Vec::new()
    }

    fn usage(&self, disk: &str) -> Usage {
        let disks = self.disks.lock().unwrap();
        let sigs = disks.iter().find(|(d, _)| d.name == disk).map(|(_, s)| s);
        match sigs {
            Some(s) if s.contains(&Signature::Gpt) || s.contains(&Signature::Mbr) => {
                Usage::Partitioned
            }
            _ => Usage::Unused,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_partitions() {
        let inv = FakeInventory::new(vec![(
            FakeInventory::disk("sdb", "0x5000c500000000b0", "B", 1 << 30),
            vec![],
        )]);
        for p in [
            "/dev/sdb",
            "/dev/sdb1",
            "/dev/disk/by-id/wwn-0x5000c500000000b0-part1",
        ] {
            assert_eq!(
                inv.disk_for_path(Path::new(p)).as_deref(),
                Some("sdb"),
                "{p}"
            );
        }
        assert_eq!(inv.disk_for_path(Path::new("/dev/sdba")), None);
    }

    #[test]
    fn wipe_clears_signatures() {
        let inv = FakeInventory::new(vec![(
            FakeInventory::disk("sdb", "0x1", "B", 1),
            vec![Signature::Gpt],
        )]);
        let d = inv.disks().unwrap().remove(0);
        inv.wipe(&d).unwrap();
        assert!(inv.signatures(&d).unwrap().is_empty());
        assert_eq!(inv.wiped(), ["sdb"]);
    }
}
