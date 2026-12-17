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
    out.into_iter().map(|(_, d)| d).collect()
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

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
