use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::{Bay, Disk, Inventory, Signature, Usage, normalize_wwn, probe, wipe};

/// Kernel block devices that are never physical disks.
const SKIP_PREFIXES: &[&str] = &["loop", "ram", "zram", "dm-", "md", "sr", "zd", "nbd", "fd"];

/// Discovers disks from `/sys/block` and resolves stable names from `/dev/disk/by-id`.
pub struct SysfsInventory {
    sys: PathBuf,
    dev: PathBuf,
    mountinfo: PathBuf,
}

impl Default for SysfsInventory {
    fn default() -> Self {
        Self::new("/sys", "/dev")
    }
}

pub(crate) fn read_trim(p: impl AsRef<Path>) -> Option<String> {
    let s = fs::read_to_string(p).ok()?;
    let s = s.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!s.is_empty()).then(|| s.to_string())
}

/// The devices built on the disk or partition at `dir`.
fn holders(dir: &Path) -> Vec<String> {
    fs::read_dir(dir.join("holders"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

/// Serial number from SCSI VPD page 0x80: a 4-byte header, then the ASCII serial.
fn vpd80_serial(p: &Path) -> Option<String> {
    let b = fs::read(p).ok()?;
    let len = *b.get(3)? as usize;
    let s = String::from_utf8_lossy(b.get(4..4 + len)?)
        .trim()
        .to_string();
    (!s.is_empty()).then_some(s)
}

fn is_whole_disk(name: &str) -> bool {
    !SKIP_PREFIXES.iter().any(|p| name.starts_with(p))
        && !(name.starts_with("mmcblk") && (name.contains("boot") || name.ends_with("rpmb")))
}

/// Accept only identifiers that are real world-wide names, not vendor/serial strings.
fn wwn_from(id: &str) -> Option<String> {
    let n = normalize_wwn(id);
    (n.starts_with("0x") || n.starts_with("eui.")).then_some(n)
}

impl SysfsInventory {
    pub fn new(sys: impl Into<PathBuf>, dev: impl Into<PathBuf>) -> Self {
        Self {
            sys: sys.into(),
            dev: dev.into(),
            mountinfo: "/proc/self/mountinfo".into(),
        }
    }

    /// The folders of a disk and its partitions.
    fn disk_and_partitions(&self, name: &str) -> io::Result<Vec<PathBuf>> {
        let base = self.sys.join("block").join(name);
        let parts: Vec<_> = fs::read_dir(&base)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.join("partition").exists())
            .collect();
        Ok([base].into_iter().chain(parts).collect())
    }

    /// by-id link names that point at `name`, best first.
    fn by_id_links(&self, name: &str) -> Vec<String> {
        let dir = self.dev.join("disk/by-id");
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut links: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let link = e.file_name().into_string().ok()?;
                if link.contains("-part") {
                    return None;
                }
                let target = fs::canonicalize(e.path()).ok()?;
                (target.file_name()? == name).then_some(link)
            })
            .collect();
        let rank = |l: &str| {
            ["wwn-", "nvme-eui.", "scsi-", "ata-", "nvme-"]
                .iter()
                .position(|p| l.starts_with(p))
                .unwrap_or(9)
        };
        links.sort_by(|a, b| rank(a).cmp(&rank(b)).then(a.cmp(b)));
        links
    }

    fn disk(&self, name: &str) -> Option<Disk> {
        let base = self.sys.join("block").join(name);
        let sectors: u64 = read_trim(base.join("size"))?.parse().ok()?;
        if sectors == 0 {
            return None;
        }
        let links = self.by_id_links(name);
        let wwn = read_trim(base.join("device/wwid"))
            .or_else(|| read_trim(base.join("wwid")))
            .and_then(|w| wwn_from(&w))
            .or_else(|| {
                links
                    .iter()
                    .find_map(|l| l.strip_prefix("wwn-").and_then(wwn_from))
            });
        let serial = read_trim(base.join("device/serial"))
            .or_else(|| read_trim(base.join("serial")))
            .or_else(|| vpd80_serial(&base.join("device/vpd_pg80")));
        Some(Disk {
            name: name.to_string(),
            path: self.dev.join(name),
            by_id: links.first().map(|l| self.dev.join("disk/by-id").join(l)),
            wwn,
            serial,
            model: read_trim(base.join("device/model")),
            size_bytes: sectors * 512,
            rotational: read_trim(base.join("queue/rotational")).map(|r| r == "1"),
            removable: read_trim(base.join("removable")).as_deref() == Some("1"),
        })
    }
}

impl Inventory for SysfsInventory {
    fn disks(&self) -> io::Result<Vec<Disk>> {
        let mut out: Vec<Disk> = fs::read_dir(self.sys.join("block"))?
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| is_whole_disk(n))
            .filter_map(|n| self.disk(&n))
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    fn signatures(&self, disk: &Disk) -> io::Result<Vec<Signature>> {
        let mut f = fs::File::open(&disk.path)?;
        probe(&mut f, disk.size_bytes)
    }

    fn wipe(&self, disk: &Disk) -> io::Result<()> {
        for dir in self.disk_and_partitions(&disk.name)? {
            let holders = holders(&dir);
            if !holders.is_empty() {
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                return Err(io::Error::other(format!(
                    "{name} is in use by {}",
                    holders.join(", ")
                )));
            }
        }
        wipe(&disk.path, disk.size_bytes)
    }

    fn disk_for_path(&self, path: &Path) -> Option<String> {
        let path = match path.strip_prefix("/dev") {
            Ok(rest) => self.dev.join(rest),
            Err(_) => path.to_path_buf(),
        };
        let node = fs::canonicalize(path).ok()?;
        let name = node.file_name()?.to_str()?;
        let class = fs::canonicalize(self.sys.join("class/block").join(name)).ok()?;
        if class.join("partition").exists() {
            Some(class.parent()?.file_name()?.to_str()?.to_string())
        } else {
            Some(name.to_string())
        }
    }

    fn bay(&self, disk: &str) -> Option<Bay> {
        crate::bay::find(&self.sys, disk)
    }

    fn empty_bays(&self) -> Vec<Bay> {
        crate::bay::empty(&self.sys)
    }

    fn usage(&self, disk: &str) -> Usage {
        let dirs = self.disk_and_partitions(disk).unwrap_or_default();
        let mounts = fs::read_to_string(&self.mountinfo).unwrap_or_default();
        let mounted: Vec<_> = mounts.lines().filter_map(|l| l.split(' ').nth(2)).collect();
        let used = dirs.iter().any(|d| {
            let number = read_trim(d.join("dev"));
            !holders(d).is_empty() || number.is_some_and(|n| mounted.contains(&&n[..]))
        });
        match dirs.len() {
            _ if used => Usage::Host,
            0 | 1 => Usage::Unused,
            _ => Usage::Partitioned,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        inv: SysfsInventory,
        root: PathBuf,
    }

    fn write(p: PathBuf, contents: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, contents).unwrap();
    }

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let sys = root.join("sys");
        let dev = root.join("dev");

        // SATA disk behind SCSI: WWN in wwid, serial in VPD page 0x80, one partition.
        let sda = sys.join("block/sda");
        write(sda.join("size"), b"23437770752\n");
        write(sda.join("device/wwid"), b"naa.5000c500a1b2c3d4\n");
        let mut vpd = vec![0, 0x80, 0, 8];
        vpd.extend_from_slice(b"ZCH0FFE1");
        write(sda.join("device/vpd_pg80"), &vpd);
        write(sda.join("device/model"), b"ST12000VN0007-2G\n");
        write(sda.join("queue/rotational"), b"1\n");
        write(sda.join("removable"), b"0\n");
        write(sda.join("sda1/partition"), b"1\n");

        // NVMe: wwid on the block device, serial file.
        let nvme = sys.join("block/nvme0n1");
        write(nvme.join("size"), b"1953525168\n");
        write(nvme.join("wwid"), b"eui.0025388b01234567\n");
        write(nvme.join("device/serial"), b"S4EWNX0R123456   \n");
        write(nvme.join("queue/rotational"), b"0\n");

        // SATA disk without a real WWN: only a t10 identifier, WWN comes from by-id.
        let sdb = sys.join("block/sdb");
        write(sdb.join("size"), b"1000\n");
        write(sdb.join("device/wwid"), b"t10.ATA     SomeDisk  XYZ\n");

        // Things to skip.
        write(sys.join("block/loop0/size"), b"100\n");
        write(sys.join("block/sr0/size"), b"100\n");
        write(sys.join("block/sdz/size"), b"0\n");

        fs::create_dir_all(sys.join("class/block")).unwrap();
        for (name, target) in [
            ("sda", "../../block/sda"),
            ("sda1", "../../block/sda/sda1"),
            ("nvme0n1", "../../block/nvme0n1"),
            ("sdb", "../../block/sdb"),
        ] {
            symlink(target, sys.join("class/block").join(name)).unwrap();
        }

        for n in ["sda", "sda1", "nvme0n1", "sdb"] {
            write(dev.join(n), b"");
        }
        let byid = dev.join("disk/by-id");
        fs::create_dir_all(&byid).unwrap();
        for (link, target) in [
            ("ata-ST12000VN0007_ZCH0FFE1", "../../sda"),
            ("wwn-0x5000c500a1b2c3d4", "../../sda"),
            ("wwn-0x5000c500a1b2c3d4-part1", "../../sda1"),
            ("nvme-eui.0025388b01234567", "../../nvme0n1"),
            ("wwn-0x50014ee2b0000001", "../../sdb"),
        ] {
            symlink(target, byid.join(link)).unwrap();
        }

        Fixture {
            inv: SysfsInventory::new(&sys, &dev),
            root,
            _tmp: tmp,
        }
    }

    #[test]
    fn discovers_disks() {
        let f = fixture();
        let disks = f.inv.disks().unwrap();
        let names: Vec<_> = disks.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["nvme0n1", "sda", "sdb"]);

        let sda = &disks[1];
        assert_eq!(sda.wwn.as_deref(), Some("0x5000c500a1b2c3d4"));
        assert_eq!(sda.serial.as_deref(), Some("ZCH0FFE1"));
        assert_eq!(sda.model.as_deref(), Some("ST12000VN0007-2G"));
        assert_eq!(sda.size_bytes, 23437770752 * 512);
        assert_eq!(sda.rotational, Some(true));
        assert!(!sda.removable);
        assert_eq!(
            sda.by_id.as_deref(),
            Some(
                f.root
                    .join("dev/disk/by-id/wwn-0x5000c500a1b2c3d4")
                    .as_path()
            )
        );
        assert!(sda.matches_wwn("naa.5000C500A1B2C3D4"));
        assert!(sda.matches_serial("ZCH0FFE1"));

        let nvme = &disks[0];
        assert_eq!(nvme.wwn.as_deref(), Some("eui.0025388b01234567"));
        assert_eq!(nvme.serial.as_deref(), Some("S4EWNX0R123456"));
        assert_eq!(nvme.rotational, Some(false));

        let sdb = &disks[2];
        assert_eq!(sdb.wwn.as_deref(), Some("0x50014ee2b0000001"));
        assert_eq!(sdb.serial, None);
    }

    #[test]
    fn maps_partitions_to_disks() {
        let f = fixture();
        let part = f.root.join("dev/disk/by-id/wwn-0x5000c500a1b2c3d4-part1");
        assert_eq!(f.inv.disk_for_path(&part).as_deref(), Some("sda"));
        assert_eq!(
            f.inv.disk_for_path(&f.root.join("dev/nvme0n1")).as_deref(),
            Some("nvme0n1")
        );
        assert_eq!(f.inv.disk_for_path(Path::new("/nonexistent/file")), None);
    }

    #[test]
    fn says_what_a_disk_is_used_for() {
        let mut f = fixture();
        f.inv.mountinfo = f.root.join("mountinfo");
        assert_eq!(f.inv.usage("sda"), Usage::Partitioned);
        assert_eq!(f.inv.usage("sdb"), Usage::Unused);

        write(f.root.join("sys/block/sda/sda1/dev"), b"8:1\n");
        let mounts = |number: &str| format!("36 35 {number} / /boot rw - vfat /dev/sda1 rw\n");
        write(f.inv.mountinfo.clone(), mounts("8:17").as_bytes());
        assert_eq!(f.inv.usage("sda"), Usage::Partitioned);
        write(f.inv.mountinfo.clone(), mounts("8:1").as_bytes());
        assert_eq!(f.inv.usage("sda"), Usage::Host);

        fs::create_dir_all(f.root.join("sys/block/sdb/holders/dm-0")).unwrap();
        assert_eq!(f.inv.usage("sdb"), Usage::Host);
    }

    #[test]
    fn wipe_refuses_disks_with_holders() {
        let f = fixture();
        let sda = f
            .inv
            .disks()
            .unwrap()
            .into_iter()
            .find(|d| d.name == "sda")
            .unwrap();
        fs::create_dir_all(f.root.join("sys/block/sda/sda1/holders/dm-0")).unwrap();
        let err = f.inv.wipe(&sda).unwrap_err();
        assert!(err.to_string().contains("sda1 is in use by dm-0"), "{err}");
    }

    #[test]
    fn rebases_dev_paths() {
        let f = fixture();
        assert_eq!(
            f.inv.disk_for_path(Path::new("/dev/sda1")).as_deref(),
            Some("sda")
        );
    }
}
