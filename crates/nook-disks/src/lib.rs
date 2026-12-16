//! Disk discovery by stable identity, signature probing and wiping.

mod bay;
pub mod fake;
mod probe;
mod sysfs;

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use bay::{Bay, is_lit, set_light};
pub use probe::{probe, wipe, wipe_file};
pub use sysfs::SysfsInventory;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
    /// Kernel name, such as `sda` or `nvme0n1`.
    pub name: String,
    /// Kernel device node, such as `/dev/sda`.
    pub path: PathBuf,
    /// A `/dev/disk/by-id` link to this disk, preferring WWN-based names.
    pub by_id: Option<PathBuf>,
    /// Normalized WWN: `0x` + hex for NAA identifiers, `eui.` + hex for NVMe EUI-64.
    pub wwn: Option<String>,
    pub serial: Option<String>,
    pub model: Option<String>,
    pub size_bytes: u64,
    pub rotational: Option<bool>,
    pub removable: bool,
}

impl Disk {
    /// The path to hand to ZFS: the by-id link when there is one.
    pub fn stable_path(&self) -> &Path {
        self.by_id.as_deref().unwrap_or(&self.path)
    }

    pub fn matches_wwn(&self, wwn: &str) -> bool {
        self.wwn.as_deref().is_some_and(|w| w == normalize_wwn(wwn))
    }

    pub fn matches_serial(&self, serial: &str) -> bool {
        self.serial.as_deref() == Some(serial)
    }
}

/// Something found on a disk that means it may hold data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signature {
    Gpt,
    Mbr,
    Zfs,
    Ext,
    Xfs,
    Btrfs,
    Luks,
    Ntfs,
    Swap,
    Lvm,
    Md,
    /// Non-zero bytes that match no known format.
    Other,
}

impl std::fmt::Display for Signature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Signature::Gpt => "gpt",
            Signature::Mbr => "mbr",
            Signature::Zfs => "zfs",
            Signature::Ext => "ext",
            Signature::Xfs => "xfs",
            Signature::Btrfs => "btrfs",
            Signature::Luks => "luks",
            Signature::Ntfs => "ntfs",
            Signature::Swap => "swap",
            Signature::Lvm => "lvm",
            Signature::Md => "md",
            Signature::Other => "unrecognized data",
        };
        f.write_str(s)
    }
}

/// What a disk outside every pool is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Usage {
    /// Something on it is mounted, or the kernel built another device on it.
    Host,
    /// Has partitions that nothing uses.
    Partitioned,
    /// Neither, which doesn't mean it is blank.
    Unused,
}

pub trait Inventory: Send + Sync {
    fn disks(&self) -> io::Result<Vec<Disk>>;
    fn signatures(&self, disk: &Disk) -> io::Result<Vec<Signature>>;
    /// Destroy partition tables, filesystem signatures and ZFS labels (including
    /// those inside GPT partitions). Refuses a disk that is in use.
    fn wipe(&self, disk: &Disk) -> io::Result<()>;
    /// The kernel name of the whole disk that a device path (possibly a partition) is on.
    fn disk_for_path(&self, path: &Path) -> Option<String>;
    /// The drive bay the disk named `disk` is in, if the host can tell.
    fn bay(&self, disk: &str) -> Option<Bay>;
    /// The bays their enclosure says nothing is in.
    fn empty_bays(&self) -> Vec<Bay>;
    /// Found without reading the disk, which could wake it.
    fn usage(&self, disk: &str) -> Usage;
}

/// Normalize the WWN spellings found in sysfs, by-id links and configs to one form.
pub fn normalize_wwn(s: &str) -> String {
    let s = s.trim().to_ascii_lowercase();
    let s = s.strip_prefix("wwn-").unwrap_or(&s);
    if let Some(hex) = s.strip_prefix("naa.") {
        format!("0x{hex}")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wwn_spellings_agree() {
        for s in [
            "naa.5000C500A1B2C3D4",
            "0x5000c500a1b2c3d4",
            "wwn-0x5000c500a1b2c3d4",
            " 0X5000C500A1B2C3D4 ",
        ] {
            assert_eq!(normalize_wwn(s), "0x5000c500a1b2c3d4", "{s}");
        }
        assert_eq!(
            normalize_wwn("eui.0025388B01234567"),
            "eui.0025388b01234567"
        );
    }
}
