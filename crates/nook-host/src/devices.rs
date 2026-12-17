//! The host's devices that a workload can be given.

use std::fs;
use std::path::Path;

use nook_config::DeviceKind;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceInfo {
    /// What the config calls it.
    pub path: String,
    pub kind: DeviceKind,
    /// The kernel driver it has.
    pub driver: String,
    /// The workloads that are given it.
    pub workloads: Vec<String>,
}

/// A device is listed once, by the first of these that has it.
const DIRS: [&str; 3] = [
    "/dev/serial/by-id",
    "/dev/serial/by-path",
    "/dev/dri/by-path",
];

/// Where the kernel lists the PCI devices.
const PCI: &str = "sys/bus/pci/devices";

/// The drivers for the GPU at the PCI address `address`, if Nook has any. Two
/// for Intel's, each of which takes the ones it is for.
pub fn gpu_drivers(root: &Path, address: &str) -> Option<&'static [&'static str]> {
    let read = |file: &str| fs::read_to_string(root.join(PCI).join(address).join(file)).ok();
    // A display controller of any kind.
    if !read("class")?.starts_with("0x03") {
        return None;
    }
    match read("vendor")?.trim() {
        "0x1002" => Some(&["amdgpu"]),
        "0x1af4" => Some(&["virtio_gpu"]),
        "0x8086" => Some(&["i915", "xe"]),
        _ => None,
    }
}

fn class(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Serial => "tty",
        DeviceKind::Gpu => "drm",
    }
}

/// Those attached to the host whose filesystem is at `root`.
pub fn list(root: &Path) -> Vec<DeviceInfo> {
    let mut out: Vec<(std::ffi::OsString, DeviceInfo)> = Vec::new();
    for dir in DIRS {
        let mut here = Vec::new();
        for e in fs::read_dir(root.join(&dir[1..])).into_iter().flatten() {
            let Ok(e) = e else { continue };
            let path = format!("{dir}/{}", e.file_name().to_string_lossy());
            let Some(kind) = nook_config::device_kind(&path) else {
                continue;
            };
            let node = fs::read_link(e.path()).unwrap_or_default();
            let Some(node) = node.file_name() else {
                continue;
            };
            if out.iter().chain(&here).any(|(n, _)| n == node) {
                continue;
            }
            let driver = root
                .join("sys/class")
                .join(class(kind))
                .join(node)
                .join("device/driver");
            let driver = fs::read_link(driver).unwrap_or_default();
            here.push((
                node.to_os_string(),
                DeviceInfo {
                    path,
                    kind,
                    driver: driver
                        .file_name()
                        .map(|d| d.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    workloads: Vec::new(),
                },
            ));
        }
        here.sort_by(|a, b| a.1.path.cmp(&b.1.path));
        out.extend(here);
    }
    let mut out: Vec<_> = out.into_iter().map(|(_, d)| d).collect();
    // A GPU has a node only once its driver is loaded.
    let mut idle = Vec::new();
    for e in fs::read_dir(root.join(PCI)).into_iter().flatten().flatten() {
        let address = e.file_name().to_string_lossy().into_owned();
        let path = nook_config::gpu_at(&address);
        if gpu_drivers(root, &address).is_some() && out.iter().all(|d| d.path != path) {
            idle.push(DeviceInfo {
                path,
                kind: DeviceKind::Gpu,
                driver: String::new(),
                workloads: Vec::new(),
            });
        }
    }
    idle.sort_by(|a, b| a.path.cmp(&b.path));
    out.extend(idle);
    out
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn gpus_without_a_driver_are_listed_too() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let pci = |address: &str, class: &str, vendor: &str| {
            let at = root.join(PCI).join(address);
            fs::create_dir_all(&at).unwrap();
            fs::write(at.join("class"), format!("{class}\n")).unwrap();
            fs::write(at.join("vendor"), format!("{vendor}\n")).unwrap();
        };
        pci("0000:00:02.0", "0x030000", "0x8086");
        pci("0000:03:00.0", "0x038000", "0x1002");
        pci("0000:04:00.0", "0x030000", "0x10de");
        pci("0000:00:1f.0", "0x060100", "0x8086");
        fs::create_dir_all(root.join("dev/dri/by-path")).unwrap();
        symlink(
            "../renderD128",
            root.join("dev/dri/by-path/pci-0000:03:00.0-render"),
        )
        .unwrap();
        let paths: Vec<_> = list(root).into_iter().map(|d| d.path).collect();
        assert_eq!(
            paths,
            [
                "/dev/dri/by-path/pci-0000:03:00.0-render",
                "/dev/dri/by-path/pci-0000:00:02.0-render",
            ]
        );
        assert_eq!(gpu_drivers(root, "0000:00:02.0"), Some(&["i915", "xe"][..]));
        assert_eq!(gpu_drivers(root, "0000:04:00.0"), None);
        assert_eq!(gpu_drivers(root, "0000:00:1f.0"), None);
        assert_eq!(gpu_drivers(root, "0000:09:00.0"), None);
    }

    #[test]
    fn each_device_is_listed_once_by_its_stable_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let link = |at: &str, to: &str| {
            let at = root.join(at);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            symlink(to, at).unwrap();
        };
        link("dev/serial/by-id/usb-Stick_1-if00", "../../ttyACM0");
        link("dev/serial/by-path/pci-0-usb-1:1.0", "../../ttyACM0");
        link("dev/serial/by-path/pci-0-usb-2:1.0", "../../ttyUSB0");
        link("dev/dri/by-path/pci-0000:00:02.0-card", "../card0");
        link("dev/dri/by-path/pci-0000:00:02.0-render", "../renderD128");
        link("sys/class/drm/renderD128/device/driver", "/x/drivers/i915");
        let found = list(root);
        let paths: Vec<_> = found.iter().map(|d| &d.path[..]).collect();
        assert_eq!(
            paths,
            [
                "/dev/serial/by-id/usb-Stick_1-if00",
                "/dev/serial/by-path/pci-0-usb-2:1.0",
                "/dev/dri/by-path/pci-0000:00:02.0-render",
            ]
        );
        assert_eq!(
            (found[2].kind, &found[2].driver[..]),
            (DeviceKind::Gpu, "i915")
        );
        assert!(list(&root.join("none")).is_empty());
    }
}
