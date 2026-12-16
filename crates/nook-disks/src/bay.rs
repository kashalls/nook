//! Drive bays and their lights, as the kernel's SAS/SATA enclosure (SES) and
//! NVMe (NPEM) support shows them in sysfs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::sysfs::read_trim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bay {
    /// The enclosure's own identifier; empty for NVMe, whose slots are the host's.
    pub enclosure: String,
    /// The slot's number, or empty if the host doesn't say.
    pub slot: String,
    /// The files that show and set the lights, where the bay has them.
    pub fault: Option<PathBuf>,
    pub locate: Option<PathBuf>,
}

/// Whether the light behind `file` has been turned on. An enclosure also
/// reports faults it senses itself, as 4, which can't be turned off.
pub fn is_lit(file: &Path) -> io::Result<bool> {
    let n: u32 = fs::read_to_string(file)?.trim().parse().unwrap_or(0);
    Ok(n & 3 != 0)
}

pub fn set_light(file: &Path, on: bool) -> io::Result<()> {
    fs::write(file, if on { "1" } else { "0" })
}

/// The bay of the disk named `disk`, if it is in one the kernel knows.
pub(crate) fn find(sys: &Path, disk: &str) -> Option<Bay> {
    let dev = fs::canonicalize(sys.join("block").join(disk).join("device")).ok()?;
    if disk.starts_with("nvme") {
        nvme(sys, &fs::canonicalize(dev.join("device")).ok()?)
    } else {
        enclosure(&dev)
    }
}

pub(crate) fn empty(sys: &Path) -> Vec<Bay> {
    let dirs = |p: &Path| fs::read_dir(p).into_iter().flatten().flatten();
    let mut bays: Vec<Bay> = dirs(&sys.join("class/enclosure"))
        .filter_map(|e| fs::canonicalize(e.path()).ok())
        .flat_map(|e| dirs(&e).map(|c| c.path()).collect::<Vec<_>>())
        .filter(|c| {
            read_trim(c.join("type")).is_some_and(|t| t == "device" || t == "array device")
                && read_trim(c.join("status")).as_deref() == Some("not installed")
                && !c.join("device").exists()
        })
        .filter_map(|c| slot(&c))
        .collect();
    bays.sort_by(|a, b| {
        let key = |b: &Bay| {
            (
                b.enclosure.clone(),
                b.slot.parse::<u32>().ok(),
                b.slot.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    bays
}

fn enclosure(dev: &Path) -> Option<Bay> {
    let link = fs::read_dir(dev).ok()?.flatten().find(|e| {
        e.file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("enclosure_device:"))
    })?;
    slot(&fs::canonicalize(link.path()).ok()?)
}

/// The bay at `bay`, a folder in its enclosure's.
fn slot(bay: &Path) -> Option<Bay> {
    let light = |name: &str| Some(bay.join(name)).filter(|p| p.exists());
    Some(Bay {
        enclosure: read_trim(bay.parent()?.join("id")).unwrap_or_default(),
        slot: read_trim(bay.join("slot")).unwrap_or_default(),
        fault: light("fault"),
        locate: light("locate"),
    })
}

/// The lights belong to the SSD or to the port it is plugged into.
fn nvme(sys: &Path, pci: &Path) -> Option<Bay> {
    let light = |name: &str| {
        let suffix = format!(":enclosure:{name}");
        [Some(pci), pci.parent()]
            .into_iter()
            .flatten()
            .filter_map(|d| fs::read_dir(d.join("leds")).ok())
            .flat_map(|d| d.flatten())
            .find(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(&suffix)))
            .map(|e| e.path().join("brightness"))
    };
    // Slots are listed without the function: 0000:01:00, not 0000:01:00.0.
    let (address, _) = pci.file_name()?.to_str()?.rsplit_once('.')?;
    let slot = fs::read_dir(sys.join("bus/pci/slots"))
        .ok()
        .into_iter()
        .flat_map(|d| d.flatten())
        .find(|e| read_trim(e.path().join("address")).as_deref() == Some(address))
        .and_then(|e| e.file_name().into_string().ok());
    let (fault, locate) = (light("fail"), light("locate"));
    if slot.is_none() && fault.is_none() && locate.is_none() {
        return None;
    }
    Some(Bay {
        enclosure: String::new(),
        slot: slot.unwrap_or_default(),
        fault,
        locate,
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn write(p: PathBuf, contents: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, contents).unwrap();
    }

    fn block(sys: &Path, disk: &str, device: &Path) {
        let dir = sys.join("block").join(disk);
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(device).unwrap();
        symlink(device, dir.join("device")).unwrap();
    }

    #[test]
    fn finds_a_sas_bay_and_its_lights() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path();
        let dev = sys.join("devices/host0/0:0:5:0");
        block(sys, "sda", &dev);
        assert_eq!(find(sys, "sda"), None);

        let slot = sys.join("devices/host0/0:0:8:0/enclosure/0:0:8:0/Slot 06");
        write(slot.join("slot"), "5\n");
        write(slot.join("fault"), "0\n");
        write(slot.join("locate"), "0\n");
        write(slot.parent().unwrap().join("id"), "0x500304800000003f\n");
        symlink(&slot, dev.join("enclosure_device:Slot 06")).unwrap();

        let bay = find(sys, "sda").unwrap();
        assert_eq!(
            (bay.enclosure.as_str(), bay.slot.as_str()),
            ("0x500304800000003f", "5")
        );
        let fault = bay.fault.unwrap();
        for (value, lit) in [("2\n", true), ("6\n", true), ("4\n", false)] {
            fs::write(&fault, value).unwrap();
            assert_eq!(is_lit(&fault).unwrap(), lit, "{value}");
        }
        set_light(&fault, true).unwrap();
        assert!(is_lit(&fault).unwrap());
    }

    #[test]
    fn finds_bays_with_nothing_in_them() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path();
        assert_eq!(empty(sys), []);
        let enclosure = sys.join("devices/host0/0:0:8:0/enclosure/0:0:8:0");
        write(enclosure.join("id"), "0x1\n");
        let component = |name: &str, kind: &str, status: &str| {
            let dir = enclosure.join(name);
            write(dir.join("type"), kind);
            write(dir.join("status"), status);
            write(dir.join("slot"), name);
            dir
        };
        component("10", "array device\n", "not installed\n");
        component("9", "device\n", "not installed\n");
        component("8", "array device\n", "unsupported\n");
        let used = component("7", "array device\n", "not installed\n");
        fs::create_dir_all(used.join("device")).unwrap();
        fs::create_dir_all(sys.join("class/enclosure")).unwrap();
        symlink(&enclosure, sys.join("class/enclosure/0:0:8:0")).unwrap();
        let slots: Vec<_> = empty(sys).into_iter().map(|b| b.slot).collect();
        assert_eq!(slots, ["9", "10"]);
    }

    #[test]
    fn finds_an_nvme_bay_on_the_port() {
        let tmp = tempfile::tempdir().unwrap();
        let sys = tmp.path();
        let port = sys.join("devices/pci0000:00/0000:00:01.0");
        let pci = port.join("0000:01:00.0");
        let ctrl = pci.join("nvme/nvme0");
        block(sys, "nvme0n1", &ctrl);
        symlink(&pci, ctrl.join("device")).unwrap();
        assert_eq!(find(sys, "nvme0n1"), None);

        write(sys.join("bus/pci/slots/2/address"), "0000:02:00\n");
        write(sys.join("bus/pci/slots/3/address"), "0000:01:00\n");
        let led = port.join("leds/0000:00:01.0:enclosure:fail/brightness");
        write(led.clone(), "0\n");
        assert_eq!(
            find(sys, "nvme0n1"),
            Some(Bay {
                enclosure: String::new(),
                slot: "3".into(),
                fault: Some(led),
                locate: None,
            })
        );
    }
}
