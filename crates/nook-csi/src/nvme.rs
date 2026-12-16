//! Connecting to block devices with the kernel's own interface, so the image
//! needs no nvme-cli.

use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const FABRICS: &str = "/dev/nvme-fabrics";
const EALREADY: i32 = 114;

pub struct Target<'a> {
    pub address: IpAddr,
    pub nqn: &'a str,
    /// The name of this machine, and the key that the target knows it by.
    pub host: &'a str,
    pub key: &'a str,
}

/// The kernel wants one ID for each name, so it is made from that.
fn host_id(host: &str) -> String {
    let h: String = Sha256::digest(host.as_bytes())
        .iter()
        .take(16)
        .map(|b| format!("{b:02x}"))
        .collect();
    let parts = [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]];
    parts.join("-")
}

/// Connect, unless that was done before.
pub fn connect(t: &Target) -> io::Result<()> {
    // The connection outlasts any outage: giving up would lose what a pod wrote.
    let options = format!(
        "transport=tcp,traddr={},trsvcid={},nqn={},hostnqn={},hostid={},ctrl_loss_tmo=-1,dhchap_secret={}",
        t.address,
        nook_config::NVME_PORT,
        t.nqn,
        t.host,
        host_id(t.host),
        t.key,
    );
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(FABRICS)
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("open {FABRICS}: {e}; is the kernel module nvme-tcp loaded?"),
            )
        })?;
    match f.write_all(options.as_bytes()) {
        Err(e) if e.raw_os_error() != Some(EALREADY) => Err(io::Error::new(
            e.kind(),
            format!("connect to {} at {}: {e}", t.nqn, t.address),
        )),
        _ => Ok(()),
    }
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap_or_default().trim().into()
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let found = fs::read_dir(dir).into_iter().flatten().flatten();
    found.map(|e| e.path()).collect()
}

/// This machine's NVMe devices, below `/sys`.
pub struct Devices {
    sys: PathBuf,
}

impl Default for Devices {
    fn default() -> Self {
        Self { sys: "/sys".into() }
    }
}

impl Devices {
    /// The block device of the target `nqn` and its size, once it is there.
    pub fn find(&self, nqn: &str) -> Option<(PathBuf, u64)> {
        (entries(&self.sys.join("block")).into_iter())
            .filter(|b| read(b.join("device/subsysnqn")) == nqn && read(b.join("hidden")) != "1")
            .find_map(|b| {
                let sectors: u64 = read(b.join("size")).parse().ok()?;
                let name = b.file_name()?;
                (sectors > 0).then(|| (Path::new("/dev").join(name), sectors * 512))
            })
    }

    /// The same once it has at least `size`, for which the kernel may have to look again.
    pub fn wait_for(&self, nqn: &str, size: u64, time: Duration) -> io::Result<PathBuf> {
        let start = Instant::now();
        loop {
            match self.find(nqn) {
                Some((dev, now)) if now >= size && dev.exists() => return Ok(dev),
                Some(_) => self.tell(nqn, "rescan_controller")?,
                None => {}
            }
            if start.elapsed() > time {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no device of {size} bytes appeared for {nqn}"),
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// The target of the volume `name`, if this machine is connected to it.
    pub fn target_of(&self, name: &str) -> Option<String> {
        (self.controllers().into_iter().map(|(_, nqn)| nqn))
            .find(|n| nook_config::nvme_volume(n).is_some_and(|v| v.ends_with(&format!(":{name}"))))
    }

    fn controllers(&self) -> Vec<(PathBuf, String)> {
        (entries(&self.sys.join("class/nvme")).into_iter())
            .map(|c| (c.clone(), read(c.join("subsysnqn"))))
            .collect()
    }

    fn tell(&self, nqn: &str, what: &str) -> io::Result<()> {
        for (c, _) in self.controllers().iter().filter(|(_, n)| n == nqn) {
            fs::write(c.join(what), "1")?;
        }
        Ok(())
    }

    pub fn disconnect(&self, nqn: &str) -> io::Result<()> {
        self.tell(nqn, "delete_controller")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NQN: &str = "nqn.2026-12.io.github.kashalls:nook:nas:tank:k8s:pvc-1";

    #[test]
    fn finds_the_device_of_a_volume() {
        let dir = tempfile::tempdir().unwrap();
        let add = |path: &str, text: &str| {
            let f = dir.path().join(path);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, text).unwrap();
        };
        add("block/nvme0n1/device/subsysnqn", "nqn.local-disk\n");
        add("block/nvme0n1/size", "4096\n");
        add("block/nvme1c1n1/device/subsysnqn", &format!("{NQN}\n"));
        add("block/nvme1c1n1/hidden", "1\n");
        add("block/nvme1n1/device/subsysnqn", &format!("{NQN}\n"));
        add("block/nvme1n1/hidden", "0\n");
        add("block/nvme1n1/size", "2048\n");
        add("class/nvme/nvme1/subsysnqn", &format!("{NQN}\n"));
        let d = Devices {
            sys: dir.path().into(),
        };
        assert_eq!(d.find(NQN), Some(("/dev/nvme1n1".into(), 1 << 20)));
        assert_eq!(d.find("nqn.other"), None);
        assert_eq!(d.target_of("pvc-1").as_deref(), Some(NQN));
        assert_eq!(d.target_of("1"), None);
        d.disconnect(NQN).unwrap();
        assert_eq!(
            read(dir.path().join("class/nvme/nvme1/delete_controller")),
            "1"
        );
    }

    #[test]
    fn a_machine_keeps_its_id() {
        let id = host_id(&crate::host_nqn("worker-1"));
        assert_eq!(id, host_id(&crate::host_nqn("worker-1")));
        assert_ne!(id, host_id(&crate::host_nqn("worker-2")));
        let lengths: Vec<_> = id.split('-').map(str::len).collect();
        assert_eq!(lengths, [8, 4, 4, 4, 12]);
    }
}
